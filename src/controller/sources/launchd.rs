//! `launchd` observer source (architecture §5.2 "还没纳入托管的 launchd 作业"; plan.md §2 ams-watch
//! LaunchAgent row): watches launchd jobs service-manager does NOT manage (labels under
//! `app.lishuyu.service-manager.` are refused) with `launchctl print`, optionally probing a unix
//! socket (chrome-cookie-proxy), and reports through the ported AMS gates -- no kickstart, events
//! only:
//!
//! | AMS                                         | here                                        |
//! |---------------------------------------------|---------------------------------------------|
//! | `ams.ops.observe.launchd.parse_print`       | [`parse_print`]                             |
//! | `JobGate` `job_down` (2 ticks, every 30 min)| `launchd.job_down` (error)                  |
//! | `JobGate` `job_flap` (≥3 runs in 10 min)    | `launchd.restart_storm` (warning)           |
//! | `JobGate` `job_exit` (interval job, ≠0)     | `launchd.job_failed` (warning)              |
//! | `HealthGate` (3 failed socket probes)       | `launchd.job_unhealthy` (error)             |
//! | `ams.ops.observe.health.unix_socket`        | [`socket_probe`]                            |
//!
//! Added: `launchd.job_recovered` (info) when a reported-down job runs again, so the hub's
//! event_state rule can resolve.
//!
//! config: `{ "jobs": [ { "id": "chrome-cookie-proxy", "target": "gui/501/com.x" | "com.x",
//! "expect": "running" | "interval" | "observe", "socket"?: "/path" } ] }`

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::core::{Ctx, Gauge, Tick};
use super::exec::run_cmd;
use super::gate::{Expect, GateConfig, HealthGate, JobGate, JobIncident, JobState};
use crate::model::event::Severity;

pub const MANAGED_PREFIX: &str = "app.lishuyu.service-manager.";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    #[serde(default)]
    pub id: Option<String>,
    pub target: String,
    #[serde(default = "observe")]
    pub expect: String,
    #[serde(default)]
    pub socket: Option<String>,
}
fn observe() -> String {
    "observe".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchdConfig {
    pub jobs: Vec<JobConfig>,
}

/// `ams.ops.observe.launchd.parse_print`: top-level keys only (exactly one tab of indent).
pub fn parse_print(text: &str) -> JobState {
    let mut got: std::collections::HashMap<&str, String> = Default::default();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix('\t') else { continue };
        if rest.starts_with(['\t', ' ']) {
            continue;
        }
        let Some((k, v)) = rest.split_once(" = ") else { continue };
        if matches!(k, "state" | "pid" | "runs" | "last exit code" | "last terminating signal") && !v.is_empty() {
            got.entry(k).or_insert_with(|| v.trim().to_string());
        }
    }
    let num = |k: &str| -> Option<i64> {
        let v = got.get(k)?;
        let end = v.char_indices().find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && *c == '-'))).map(|(i, _)| i).unwrap_or(v.len());
        v[..end].parse().ok()
    };
    JobState {
        loaded: true,
        state: got.get("state").cloned().unwrap_or_default(),
        pid: num("pid"),
        runs: num("runs"),
        last_exit: num("last exit code"),
        last_signal: got.get("last terminating signal").cloned().unwrap_or_default(),
        detail: String::new(),
    }
}

/// Connect-and-close probe of a unix socket (nothing is sent).
pub async fn socket_probe(path: &str, timeout: Duration) -> (bool, String) {
    match tokio::time::timeout(timeout, tokio::net::UnixStream::connect(path)).await {
        Ok(Ok(_)) => (true, "connect ok".into()),
        Ok(Err(e)) => (false, super::text::clip(&format!("{}: {e}", path), 160)),
        Err(_) => (false, format!("{path}: connect timed out")),
    }
}

struct Job {
    id: String,
    target: String,
    expect: Expect,
    socket: Option<String>,
    gate: JobGate,
    health: HealthGate,
    reported_down: bool,
}

pub struct Launchd {
    jobs: Vec<Job>,
}

fn expand_target(t: &str) -> String {
    if t.starts_with("gui/") || t.starts_with("system/") || t.starts_with("user/") {
        t.to_string()
    } else {
        // SAFETY: getuid has no failure mode.
        format!("gui/{}/{t}", unsafe { libc::getuid() })
    }
}

impl Launchd {
    pub fn new(cfg: LaunchdConfig) -> Result<Launchd, String> {
        let mut jobs = vec![];
        for j in cfg.jobs {
            let target = expand_target(&j.target);
            let label = target.rsplit('/').next().unwrap_or("");
            if label.starts_with(MANAGED_PREFIX) {
                return Err(format!("launchd: {label} is managed by service-manager; observe only unmanaged jobs"));
            }
            if label.is_empty() || label.starts_with('-') {
                return Err(format!("launchd: bad target {:?}", j.target));
            }
            let expect = match j.expect.as_str() {
                "running" => Expect::Running,
                "interval" => Expect::Interval,
                "observe" => Expect::Observe,
                e => return Err(format!("launchd: expect {e:?} not in running|interval|observe")),
            };
            jobs.push(Job {
                id: j.id.unwrap_or_else(|| label.to_string()),
                target,
                expect,
                socket: j.socket,
                gate: JobGate::new(GateConfig::default()),
                health: HealthGate::new(GateConfig::default()),
                reported_down: false,
            });
        }
        Ok(Launchd { jobs })
    }
}

fn facts(j: &JobState) -> serde_json::Value {
    json!({
        "loaded": j.loaded, "state": j.state, "pid": j.pid, "runs": j.runs,
        "last_exit": j.last_exit, "last_signal": j.last_signal, "detail": j.detail,
    })
}

fn job_event(ctx: &Ctx, job_id: &str, target: &str, ty: &str, sev: Severity, mut data: serde_json::Value) -> crate::model::event::Event {
    data["job"] = json!(job_id);
    data["target"] = json!(target);
    let mut e = ctx.event(ty, sev).data(data).correlation(&format!("launchd:{job_id}"));
    e.subject = Some(format!("launchd/{job_id}"));
    e
}

/// Events for one observation of a job (time in seconds).
fn judge(ctx: &Ctx, job: &mut Job, st: &JobState, probe: Option<(bool, String)>, now: f64) -> Vec<crate::model::event::Event> {
    let mut evs = vec![];
    for inc in job.gate.check(job.expect, st, now) {
        let (ty, sev, mut data) = match inc {
            JobIncident::Down { down_for_s } => {
                job.reported_down = true;
                ("launchd.job_down", Severity::Error, json!({ "down_for_s": down_for_s as i64 }))
            }
            JobIncident::Storm { restarts } => ("launchd.restart_storm", Severity::Warning, json!({ "restarts": restarts, "window_s": 600 })),
            JobIncident::Exit { code } => ("launchd.job_failed", Severity::Warning, json!({ "exit_code": code })),
        };
        data["facts"] = facts(st);
        evs.push(job_event(ctx, &job.id, &job.target, ty, sev, data));
    }
    if job.reported_down && st.running() {
        job.reported_down = false;
        evs.push(job_event(ctx, &job.id, &job.target, "launchd.job_recovered", Severity::Info, json!({ "facts": facts(st) })));
    }
    if let Some((ok, detail)) = probe
        && let Some(n) = job.health.check(ok, now)
    {
        let data = json!({ "socket": job.socket, "detail": detail, "consecutive_failures": n });
        evs.push(job_event(ctx, &job.id, &job.target, "launchd.job_unhealthy", Severity::Error, data));
    }
    evs
}

impl Tick for Launchd {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let mut gauges = vec![];
        let mut errors = vec![];
        for job in &mut self.jobs {
            let argv: Vec<String> = vec!["/bin/launchctl".into(), "print".into(), job.target.clone()];
            let st = match run_cmd(&argv, Duration::from_secs(15), 1 << 20).await {
                Ok(o) if o.ok() => parse_print(&o.stdout_str()),
                Ok(o) => {
                    let first = o.tail(400);
                    let first = first.lines().next().unwrap_or("").to_string();
                    JobState { loaded: false, detail: super::text::clip(&if first.is_empty() { format!("rc={:?}", o.code) } else { first }, 200), ..Default::default() }
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", job.id));
                    continue;
                }
            };
            if st.loaded && st.state.is_empty() {
                errors.push(format!("{}: launchctl print had no state field", job.id));
            }
            let probe = match &job.socket {
                Some(s) => Some(socket_probe(s, Duration::from_secs(3)).await),
                None => None,
            };
            gauges.push(Gauge::new("launchd.running", &[("job", &job.id)], st.running() as u8 as f64));
            if let Some(r) = st.runs {
                gauges.push(Gauge::new("launchd.runs", &[("job", &job.id)], r as f64));
            }
            for e in judge(ctx, job, &st, probe, crate::util::now_ms() as f64 / 1000.0) {
                ctx.send(e);
            }
        }
        ctx.set_gauges(gauges);
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINT: &str = "gui/501/com.example.proxy = {\n\tactive count = 1\n\tpath = /Users/x/Library/LaunchAgents/com.example.proxy.plist\n\tstate = running\n\n\tprogram = /usr/local/bin/proxy\n\tendpoints = {\n\t\tstate = nested-ignored\n\t}\n\truns = 7\n\tpid = 4242\n\tlast exit code = 1: Operation not permitted\n\tlast terminating signal = Killed: 9\n}\n";

    #[test]
    fn parses_launchctl_print_top_level_only() {
        let j = parse_print(PRINT);
        assert_eq!(j, JobState {
            loaded: true, state: "running".into(), pid: Some(4242), runs: Some(7), last_exit: Some(1),
            last_signal: "Killed: 9".into(), detail: String::new(),
        });
        assert!(j.running());
        let j = parse_print("x = {\n\tstate = not running\n\tlast exit code = (never exited)\n}\n");
        assert_eq!((j.state.as_str(), j.last_exit, j.pid), ("not running", None, None));
        assert_eq!(parse_print("\tlast exit code = -9\n").last_exit, Some(-9));
    }

    #[test]
    fn refuses_managed_labels_and_expands_targets() {
        let cfg = |t: &str| LaunchdConfig { jobs: vec![JobConfig { id: None, target: t.into(), expect: "running".into(), socket: None }] };
        assert!(Launchd::new(cfg("gui/501/app.lishuyu.service-manager.asr")).is_err());
        assert!(Launchd::new(cfg("app.lishuyu.service-manager.asr")).is_err());
        let l = Launchd::new(cfg("com.example.proxy")).unwrap();
        assert!(l.jobs[0].target.starts_with("gui/") && l.jobs[0].target.ends_with("/com.example.proxy"));
        assert_eq!(l.jobs[0].id, "com.example.proxy");
        assert!(Launchd::new(LaunchdConfig { jobs: vec![JobConfig { id: None, target: "x".into(), expect: "sometimes".into(), socket: None }] }).is_err());
    }

    #[test]
    fn down_recovered_and_socket_events() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("mini".into(), tx, Default::default(), "lj", "launchd");
        let mut l = Launchd::new(LaunchdConfig { jobs: vec![JobConfig { id: Some("proxy".into()), target: "gui/501/com.x".into(), expect: "running".into(), socket: Some("/tmp/x.sock".into()) }] }).unwrap();
        let job = &mut l.jobs[0];
        let down = JobState { loaded: false, detail: "Could not find service".into(), ..Default::default() };
        let up = parse_print(PRINT);
        let ty = |v: Vec<crate::model::event::Event>| v.into_iter().map(|e| e.ty).collect::<Vec<_>>();
        assert!(ty(judge(&ctx, job, &down, Some((false, "x".into())), 0.0)).is_empty());
        assert_eq!(ty(judge(&ctx, job, &down, Some((false, "x".into())), 30.0)), ["launchd.job_down"]);
        assert_eq!(ty(judge(&ctx, job, &up, Some((false, "x".into())), 60.0)), ["launchd.job_recovered", "launchd.job_unhealthy"]);
        assert!(ty(judge(&ctx, job, &up, Some((true, "ok".into())), 90.0)).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn socket_probe_connects() {
        let p = std::env::temp_dir().join(format!("sm-sock-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let ps = p.to_string_lossy().into_owned();
        assert!(!socket_probe(&ps, Duration::from_secs(1)).await.0);
        let _l = tokio::net::UnixListener::bind(&p).unwrap();
        assert!(socket_probe(&ps, Duration::from_secs(1)).await.0);
        let _ = std::fs::remove_file(&p);
    }
}
