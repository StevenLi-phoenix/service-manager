//! `command` source in queue mode: runs `argv` every interval, reads a job listing (JSON) from
//! its stdout and applies ams-watch's stuck-job judgement (`~/srv/ams-watch/watch.py` on mini,
//! `Watch.jobs` + the `jobs` branch of `Watch.candidates` + `stamp`):
//!
//! - rows = the output if it is a list, else `output[list_key]` (default `jobs`); every row must
//!   be an object, else the run fails (watch.py: "invalid jobs response");
//! - with `runs_key`, each row's runs are flattened into rows with `job_id = <id>/<run id>`
//!   (watch.py's autocut `details_base` shape, assembled by the command);
//! - a row is considered when `row[status_key]` (default `status`) is in `active`;
//!   its time is `stamp(row[timestamp_key])` (default `updated_at`; numbers are epoch seconds,
//!   strings ISO-8601, naive = local time); its budget is `stage_minutes[row[stage_key]]`
//!   (default key `stage`) else `default_minutes` (default 60);
//! - stuck when `now - time > budget * 60`; reported once per (job, stage) -- watch.py's
//!   `action = queue` with no window: one queue entry per episode, never repeated.
//!
//! Gauges (the metric + threshold half of plan.md §2): `queue.active`, `queue.stuck`,
//! `queue.oldest_age_s`, `queue.max_overrun_s`, all labelled `queue`. Events: `queue.job_stuck`
//! (warning); job ids, stages and statuses come from the application and sit in `data.untrusted`.
//!
//! config: `{ "argv": [...], "timeout_s"?: 30, "queue": { "name", "active": [...], "stage_minutes"?,
//! "default_minutes"?, "list_key"?, "status_key"?, "stage_key"?, "timestamp_key"?, "runs_key"? } }`

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::core::{Ctx, Gauge, Tick};
use super::exec::run_cmd;
use super::text::{clip, py_str, py_truthy};
use crate::model::event::{Severity, sanitize_untrusted};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSpec {
    pub name: String,
    pub active: Vec<String>,
    #[serde(default)]
    pub terminal: Vec<String>,
    #[serde(default)]
    pub stage_minutes: BTreeMap<String, f64>,
    #[serde(default = "d60")]
    pub default_minutes: f64,
    #[serde(default = "k_jobs")]
    pub list_key: String,
    #[serde(default = "k_status")]
    pub status_key: String,
    #[serde(default = "k_stage")]
    pub stage_key: String,
    #[serde(default = "k_updated")]
    pub timestamp_key: String,
    #[serde(default)]
    pub runs_key: Option<String>,
}
fn d60() -> f64 {
    60.0
}
fn k_jobs() -> String {
    "jobs".into()
}
fn k_status() -> String {
    "status".into()
}
fn k_stage() -> String {
    "stage".into()
}
fn k_updated() -> String {
    "updated_at".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandQueueConfig {
    pub argv: Vec<String>,
    #[serde(default = "d30")]
    pub timeout_s: u64,
    pub queue: QueueSpec,
}
fn d30() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stuck {
    pub item: String,
    pub stage: String,
    pub status: String,
    pub updated: String,
    pub limit_minutes: f64,
    pub age_s: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Judged {
    pub active: usize,
    pub stuck: Vec<Stuck>,
    pub oldest_age_s: Option<f64>,
    pub max_overrun_s: Option<f64>,
    /// Items present in the listing (for forgetting reported identities of vanished jobs).
    pub items: HashSet<String>,
}

/// watch.py `stamp`: numbers are epoch seconds, strings ISO-8601 (`Z` and `,` accepted).
pub fn stamp(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::String(s) => parse_iso(&s.replace('Z', "+00:00").replace(',', ".")),
        _ => None,
    }
}

/// `datetime.fromisoformat(s).timestamp()` for the common shapes: `YYYY-MM-DD`,
/// `YYYY-MM-DD[T ]HH:MM[:SS[.f]][±HH:MM|±HHMM]`; naive values are local time.
pub fn parse_iso(s: &str) -> Option<f64> {
    let s = s.trim();
    let (date, rest) = if s.len() > 10 { (s.get(..10)?, s.get(10..)?) } else { (s, "") };
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    if d.next().is_some() || date.len() != 10 || !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }
    let (mut h, mut mi, mut se, mut frac, mut off) = (0i64, 0i64, 0i64, 0.0f64, None::<i64>);
    if !rest.is_empty() {
        let mut ch = rest.chars();
        ch.next()?; // fromisoformat accepts any single separator character
        let rest = ch.as_str();
        let tz_at = rest.find(['+', '-']);
        let (time, tz) = match tz_at {
            Some(i) => (&rest[..i], Some(&rest[i..])),
            None => (rest, None),
        };
        let (hms, f) = match time.split_once('.') {
            Some((a, b)) if !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()) => (a, format!("0.{b}").parse::<f64>().ok()?),
            Some(_) => return None,
            None => (time, 0.0),
        };
        let parts: Vec<&str> = hms.split(':').collect();
        if !(2..=3).contains(&parts.len()) || parts.iter().any(|p| p.len() != 2) {
            return None;
        }
        h = parts[0].parse().ok()?;
        mi = parts[1].parse().ok()?;
        se = parts.get(2).map(|p| p.parse()).transpose().ok()?.unwrap_or(0);
        if h > 23 || mi > 59 || se > 59 {
            return None;
        }
        frac = f;
        if let Some(tz) = tz {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            let digits: String = tz[1..].chars().filter(|c| *c != ':').collect();
            if digits.len() != 4 || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let oh: i64 = digits[..2].parse().ok()?;
            let om: i64 = digits[2..].parse().ok()?;
            off = Some(sign * (oh * 3600 + om * 60));
        }
    }
    let base = match off {
        Some(o) => {
            let utc = crate::model::event::parse_rfc3339_ms(&format!("{y:04}-{mo:02}-{da:02}T{h:02}:{mi:02}:{se:02}Z"))? / 1000;
            utc - o
        }
        None => local_epoch(y, mo, da, h, mi, se)?,
    };
    Some(base as f64 + frac)
}

fn local_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    // SAFETY: zeroed tm is a valid input; mktime only reads/normalises it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = (y - 1900) as i32;
    tm.tm_mon = (mo - 1) as i32;
    tm.tm_mday = d as i32;
    tm.tm_hour = h as i32;
    tm.tm_min = mi as i32;
    tm.tm_sec = s as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    (t != -1).then_some(t as i64)
}

fn rows_of(spec: &QueueSpec, out: &Value) -> Result<Vec<serde_json::Map<String, Value>>, String> {
    let rows = match out {
        Value::Array(a) => a,
        Value::Object(o) => match o.get(&spec.list_key) {
            Some(Value::Array(a)) => a,
            _ => return Err("invalid jobs response".into()),
        },
        _ => return Err("invalid jobs response".into()),
    };
    let mut flat = vec![];
    for r in rows {
        let Value::Object(job) = r else { return Err("invalid jobs response".into()) };
        let Some(rk) = &spec.runs_key else {
            flat.push(job.clone());
            continue;
        };
        let Some(Value::Array(runs)) = job.get(rk) else { return Err("run listing is invalid".into()) };
        let jid = job.get("id").map(py_str).unwrap_or_default();
        for run in runs {
            let Value::Object(run) = run else { return Err("run listing is invalid".into()) };
            let rid = ["id", "run_id"].iter().find_map(|k| run.get(*k).filter(|v| py_truthy(v)).map(py_str)).unwrap_or_else(|| "?".into());
            let mut row = run.clone();
            row.insert("job_id".into(), Value::String(format!("{jid}/{rid}")));
            flat.push(row);
        }
    }
    Ok(flat)
}

/// The judgement on one listing at `now` (epoch seconds).
pub fn judge(spec: &QueueSpec, out: &Value, now: f64) -> Result<Judged, String> {
    let mut j = Judged::default();
    for r in rows_of(spec, out)? {
        let item = ["job_id", "id"].iter().find_map(|k| r.get(*k).filter(|v| py_truthy(v)).map(py_str)).unwrap_or_else(|| "unknown".into());
        j.items.insert(item.clone());
        let status = r.get(&spec.status_key);
        let active = matches!(status, Some(Value::String(s)) if spec.active.contains(s));
        if !active {
            continue;
        }
        j.active += 1;
        let stage = r.get(&spec.stage_key).cloned().unwrap_or(Value::Null);
        let ts = r.get(&spec.timestamp_key).cloned().unwrap_or(Value::Null);
        let limit = match &stage {
            Value::String(s) => spec.stage_minutes.get(s).copied().unwrap_or(spec.default_minutes),
            _ => spec.default_minutes,
        };
        let Some(when) = stamp(&ts) else { continue };
        let age = now - when;
        j.oldest_age_s = Some(j.oldest_age_s.map_or(age, |o: f64| o.max(age)));
        let overrun = age - limit * 60.0;
        j.max_overrun_s = Some(j.max_overrun_s.map_or(overrun, |o: f64| o.max(overrun)));
        if overrun > 0.0 {
            j.stuck.push(Stuck {
                item,
                stage: py_str(&stage),
                status: status.map(py_str).unwrap_or_default(),
                updated: py_str(&ts),
                limit_minutes: limit,
                age_s: age,
            });
        }
    }
    Ok(j)
}

pub struct CommandQueue {
    cfg: CommandQueueConfig,
    reported: HashSet<(String, String)>,
}

impl CommandQueue {
    pub fn new(cfg: CommandQueueConfig) -> Result<CommandQueue, String> {
        if cfg.argv.is_empty() {
            return Err("command: argv is empty".into());
        }
        Ok(CommandQueue { cfg, reported: HashSet::new() })
    }

    pub fn apply(&mut self, ctx: &Ctx, j: Judged) -> Vec<crate::model::event::Event> {
        let q = &self.cfg.queue.name;
        let mut g = vec![
            Gauge::new("queue.active", &[("queue", q)], j.active as f64),
            Gauge::new("queue.stuck", &[("queue", q)], j.stuck.len() as f64),
        ];
        if let Some(a) = j.oldest_age_s {
            g.push(Gauge::new("queue.oldest_age_s", &[("queue", q)], a));
        }
        if let Some(o) = j.max_overrun_s {
            g.push(Gauge::new("queue.max_overrun_s", &[("queue", q)], o));
        }
        ctx.set_gauges(g);
        self.reported.retain(|(item, _)| j.items.contains(item));
        let mut evs = vec![];
        for s in j.stuck {
            if !self.reported.insert((s.item.clone(), s.stage.clone())) {
                continue;
            }
            let u = |v: &str| sanitize_untrusted(&clip(v, 200), 400);
            let mut e = ctx
                .event("queue.job_stuck", Severity::Warning)
                .data(json!({
                    "queue": q,
                    "limit_minutes": s.limit_minutes,
                    "age_s": s.age_s.round(),
                    "untrusted": { "job": u(&s.item), "stage": u(&s.stage), "status": u(&s.status), "updated": u(&s.updated) },
                }))
                .correlation(&format!("queue:{q}:{}", super::logsrc::sig_id(&format!("{}\0{}", s.item, s.stage))));
            e.subject = Some(format!("queue/{q}"));
            evs.push(e);
        }
        evs
    }
}

impl Tick for CommandQueue {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let out = run_cmd(&self.cfg.argv, Duration::from_secs(self.cfg.timeout_s.max(1)), 2_000_000)
            .await
            .map_err(|e| format!("command: {e}"))?;
        if !out.ok() {
            return Err(format!("command exit {:?}", out.code));
        }
        if out.stdout.len() >= 2_000_000 {
            return Err("response exceeds read limit".into());
        }
        let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("command output is not JSON: {e}"))?;
        let j = judge(&self.cfg.queue, &v, crate::util::now_ms() as f64 / 1000.0)?;
        for e in self.apply(ctx, j) {
            ctx.send(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kaorou() -> QueueSpec {
        serde_json::from_value(json!({
            "name": "kaorou", "active": ["running", "pending", "queued"], "terminal": ["done", "failed", "cancelled"],
            "stage_minutes": {"download": 90, "transcribe": 120, "translate": 180, "upload": 75}, "default_minutes": 120,
        }))
        .unwrap()
    }

    #[test]
    fn stamp_matches_python_fromisoformat() {
        // datetime.fromisoformat(...).timestamp() values computed with CPython 3.15
        assert_eq!(stamp(&json!("2026-12-12T10:00:00Z")), Some(1_797_069_600.0));
        assert_eq!(stamp(&json!("2026-12-12T10:00:00.5+02:00")), Some(1_797_062_400.5));
        assert_eq!(stamp(&json!("2026-12-12 10:00:00,250-0130")), Some(1_797_075_000.25));
        assert_eq!(stamp(&json!("2026-12-12T10:00Z")), Some(1_797_069_600.0));
        assert_eq!(stamp(&json!(1_797_069_600.25)), Some(1_797_069_600.25));
        assert_eq!(stamp(&json!(null)), None);
        for bad in ["", "yesterday", "2026-13-01", "2026-12-12T25:00:00Z", "2026-12-12T10:00:00.Z"] {
            assert_eq!(stamp(&json!(bad)), None, "{bad}");
        }
        // naive = local time: same wall clock as mktime gives
        let naive = stamp(&json!("2026-07-01T12:00:00")).unwrap();
        assert_eq!(naive as i64, local_epoch(2026, 7, 1, 12, 0, 0).unwrap());
        assert_eq!(stamp(&json!("2026-12-12X10:00")).unwrap() as i64, local_epoch(2026, 12, 12, 10, 0, 0).unwrap());
    }

    #[test]
    fn kaorou_stage_budgets() {
        let now = 1_797_069_600.0;
        let iso = |ago_min: f64| crate::util::rfc3339(((now - ago_min * 60.0) * 1000.0) as i64);
        let out = json!({"jobs": [
            {"id": "a", "status": "running", "stage": "upload", "updated_at": iso(76.0)},
            {"id": "b", "status": "running", "stage": "upload", "updated_at": iso(74.0)},
            {"id": "c", "status": "pending", "stage": "mystery", "updated_at": iso(121.0)},
            {"id": "d", "status": "done", "stage": "upload", "updated_at": iso(9999.0)},
            {"id": "e", "status": "running", "stage": "translate", "updated_at": null},
            {"id": 7, "status": "queued", "stage": null, "updated_at": now - 7201.0},
            {"status": "running", "stage": "download", "updated_at": iso(91.0)},
        ]});
        let j = judge(&kaorou(), &out, now).unwrap();
        let ids: Vec<(&str, &str)> = j.stuck.iter().map(|s| (s.item.as_str(), s.stage.as_str())).collect();
        assert_eq!(ids, [("a", "upload"), ("c", "mystery"), ("7", "None"), ("unknown", "download")]);
        assert_eq!(j.active, 6);
        assert!(j.max_overrun_s.unwrap() > 0.0);
        assert!(judge(&kaorou(), &json!({"jobs": [1]}), now).is_err());
        assert!(judge(&kaorou(), &json!({"other": []}), now).is_err());
        assert!(judge(&kaorou(), &json!([]), now).unwrap().stuck.is_empty());
    }

    #[test]
    fn autocut_runs_flattened() {
        let spec: QueueSpec = serde_json::from_value(json!({
            "name": "autocut", "active": ["queued", "running"], "stage_key": "kind", "timestamp_key": "started_at",
            "stage_minutes": {"command": 60, "ingest": 120, "pipeline": 240}, "runs_key": "runs",
        }))
        .unwrap();
        let out = json!({"jobs": [{"id": "j1", "runs": [
            {"id": "r1", "status": "running", "kind": "pipeline", "started_at": 0},
            {"run_id": "r2", "status": "ok", "kind": "pipeline", "started_at": 0},
            {"status": "running", "kind": "command", "started_at": 3000},
        ]}]});
        let j = judge(&spec, &out, 7000.0).unwrap();
        let ids: Vec<&str> = j.stuck.iter().map(|s| s.item.as_str()).collect();
        assert_eq!(ids, ["j1/?"]);
        let j = judge(&spec, &out, 14_401.0 + 0.0).unwrap();
        let ids: Vec<&str> = j.stuck.iter().map(|s| s.item.as_str()).collect();
        assert_eq!(ids, ["j1/r1", "j1/?"]);
    }

    #[test]
    fn reported_once_per_job_and_stage() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("mini".into(), tx, Default::default(), "kq", "command");
        let mut q = CommandQueue::new(CommandQueueConfig { argv: vec!["x".into()], timeout_s: 1, queue: kaorou() }).unwrap();
        let listing = |stage: &str| json!({"jobs": [{"id": "a", "status": "running", "stage": stage, "updated_at": 0}]});
        assert_eq!(q.apply(&ctx, judge(&kaorou(), &listing("upload"), 1e6).unwrap()).len(), 1);
        assert_eq!(q.apply(&ctx, judge(&kaorou(), &listing("upload"), 1e6 + 60.0).unwrap()).len(), 0);
        let e = q.apply(&ctx, judge(&kaorou(), &listing("translate"), 1e6).unwrap());
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].data["untrusted"]["stage"], "translate");
        // job vanished, identity forgotten
        q.apply(&ctx, judge(&kaorou(), &json!({"jobs": []}), 1e6).unwrap());
        assert_eq!(q.apply(&ctx, judge(&kaorou(), &listing("upload"), 1e6).unwrap()).len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runs_the_command() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("mini".into(), tx, Default::default(), "kq", "command");
        let argv = vec!["/bin/sh".into(), "-c".into(), r#"echo '{"jobs":[{"id":"a","status":"running","stage":"upload","updated_at":0}]}'"#.into()];
        let mut q = CommandQueue::new(CommandQueueConfig { argv, timeout_s: 5, queue: kaorou() }).unwrap();
        q.tick(&ctx).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().ty, "queue.job_stuck");
        let mut bad = CommandQueue::new(CommandQueueConfig { argv: vec!["/bin/sh".into(), "-c".into(), "echo nope".into()], timeout_s: 5, queue: kaorou() }).unwrap();
        assert!(bad.tick(&ctx).await.unwrap_err().contains("not JSON"));
    }
}
