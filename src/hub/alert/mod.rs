//! Alert rules, alert state, silences/acks and sinks (architecture §9, §10.2).
//! Owner: hub-alerts. hub-core only uses the items below; keep their signatures.
//!
//! Two layers:
//! - **conditions** (`alert_conditions`): one per (rule, label set), `pending` (waiting for `for`) or
//!   `firing`. Threshold conditions emit the facts `resource.threshold` / `resource.recovered`.
//! - **alerts** (`alerts`): one per fingerprint = (alert name, label set). Rules that share an alert
//!   name (warning + critical variants, "A or B" rows of §9) share the alert; its severity is the
//!   highest firing member. Notifications are the events `alert.fired` (new, escalated, repeat;
//!   grouped per node over `group_wait`), `alert.resolved`, `alert.acknowledged`. Silences block
//!   `alert.fired` only; the alert is still recorded (listed as `silenced`).
//!
//! Every emitted event carries `correlationid` = fingerprint and `data.trigger` = the event that
//! opened or closed the condition (`{id, seq, type}`).
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::collect::Series;
use crate::model::event::{Event, Severity, sanitize_untrusted, ulid};
use crate::util::{DEBUG, ERROR, INFO, WARN, now_ms, rfc3339};

pub mod rules;
pub mod sinks;
pub mod store;
#[cfg(test)]
mod tests;

use rules::{AbsenceTarget, Agg, Rule, RuleKind, glob, sql_glob};

/// Re-notify a still-firing, unacknowledged alert after this long (architecture §9).
pub const REPEAT_INTERVAL_MS: i64 = 12 * rules::HOUR;
/// Alerts of one node that become due within this window go out as one `alert.fired`.
pub const GROUP_WAIT_MS: i64 = 30 * rules::SECOND;
/// Events older than this when they reach the engine (replayed from a spool) are marked `delayed`.
const DELAYED_MS: i64 = 60 * rules::SECOND;
const RESOLVED_LIST_MS: i64 = 24 * rules::HOUR;
const RESOLVED_KEEP_MS: i64 = 7 * 24 * rules::HOUR;
const PRUNE_EVERY_MS: i64 = rules::HOUR;
/// `alert.resolved` `data.reason`: the condition cleared, or the rules changed under it.
const RESOLVED_CLEARED: &str = "cleared";
const RESOLVED_RULE_CHANGED: &str = "rule_changed";
pub const SOURCE: &str = "/service-manager/hub/alert";

type Labels = Vec<(String, String)>;

fn canon(l: &Labels) -> String {
    let mut s = String::new();
    for (i, (k, v)) in l.iter().enumerate() {
        if i > 0 {
            s.push('\u{1f}');
        }
        s.push_str(k);
        s.push('=');
        s.push_str(v);
    }
    s
}

/// Labels for log lines: `k=v,k=v`.
fn show(l: &Labels) -> String {
    l.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")
}

fn labels_json(l: &Labels) -> Value {
    Value::Object(l.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect())
}

fn labels_from_json(s: &str) -> Labels {
    let mut l: Labels = serde_json::from_str::<Map<String, Value>>(s)
        .map(|m| m.into_iter().filter_map(|(k, v)| v.as_str().map(|v| (k, v.to_string()))).collect())
        .unwrap_or_default();
    l.sort();
    l
}

fn label<'a>(l: &'a Labels, k: &str) -> Option<&'a str> {
    l.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}

/// Stable, URL-safe alert id: first 16 hex chars of sha256(alert name, labels).
pub fn fingerprint(alert: &str, labels: &Labels) -> String {
    let mut h = Sha256::new();
    h.update(alert.as_bytes());
    h.update(b"\n");
    h.update(canon(labels).as_bytes());
    h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn cond_key(rule_id: &str, labels: &Labels) -> String {
    format!("{rule_id}\u{1e}{}", canon(labels))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CondState {
    Pending,
    Firing,
}

#[derive(Debug, Clone)]
struct Cond {
    rule_id: String,
    /// `Rule::selector()` when the condition opened (`None` for rows written before it was stored).
    selector: Option<String>,
    labels: Labels,
    state: CondState,
    since: i64,
    resolve_since: Option<i64>,
    value: Option<f64>,
    trigger: Option<Value>,
    delayed: bool,
}

#[derive(Debug, Clone)]
struct Alert {
    fp: String,
    name: String,
    labels: Labels,
    firing: bool,
    severity: Severity,
    summary: String,
    started_at: i64,
    resolved_at: Option<i64>,
    last_notified_at: Option<i64>,
    notified_severity: Option<Severity>,
    due_since: Option<i64>,
    acked_by: Option<String>,
    acked_at: Option<i64>,
    value: Option<f64>,
    trigger: Option<Value>,
    delayed: bool,
    members: Vec<String>,
}

/// Alert engine. Its tables (`alerts`, `alert_history`, `silences`, `sink_cursors`, ...) live in
/// hub.db and are created by `open`.
pub struct AlertEngine {
    rules: Vec<Rule>,
    /// Threshold rule indices by metric name.
    by_metric: HashMap<String, Vec<usize>>,
    /// Metric names used as ratio denominators.
    denominators: HashSet<String>,
    conds: HashMap<String, Cond>,
    alerts: HashMap<String, Alert>,
    /// Threshold sample windows: rule index, node, series key.
    bufs: HashMap<String, VecDeque<(i64, f64)>>,
    /// Last good denominator value per node and series key.
    denom: HashMap<String, f64>,
    /// Absence rules: (rule index, label key) → (labels, last seen ms).
    seen: HashMap<(usize, String), (Labels, i64)>,
    offline: HashSet<String>,
    /// Events produced outside on_event/on_frame/tick (acks, rule removals); emitted on the next tick.
    outbox: Vec<Event>,
    last_prune: i64,
}

pub struct AlertConfig {
    /// Rules file (TOML); `None` = built-in defaults from architecture §9.
    pub rules_path: Option<std::path::PathBuf>,
}

fn other_err(msg: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(msg)))
}

impl AlertEngine {
    pub fn open(db: &rusqlite::Connection, cfg: &AlertConfig) -> rusqlite::Result<AlertEngine> {
        Self::open_at(db, cfg, now_ms())
    }

    pub(crate) fn open_at(db: &Connection, cfg: &AlertConfig, now: i64) -> rusqlite::Result<AlertEngine> {
        store::create(db)?;
        let rules = rules::load(cfg.rules_path.as_deref()).map_err(|e| {
            crate::log!(ERROR, "alert", "{e}");
            other_err(e)
        })?;
        Self::with_rules(db, rules, now, cfg.rules_path.is_some())
    }

    pub(crate) fn with_rules(db: &Connection, rules: Vec<Rule>, now: i64, from_file: bool) -> rusqlite::Result<AlertEngine> {
        store::create(db)?;
        let mut by_metric: HashMap<String, Vec<usize>> = HashMap::new();
        let mut denominators = HashSet::new();
        for (i, r) in rules.iter().enumerate() {
            if let RuleKind::Threshold(t) = &r.kind {
                by_metric.entry(t.metric.clone()).or_default().push(i);
                if let Some(d) = &t.divide_by {
                    denominators.insert(d.clone());
                }
            }
        }
        let mut e = AlertEngine {
            rules,
            by_metric,
            denominators,
            conds: HashMap::new(),
            alerts: HashMap::new(),
            bufs: HashMap::new(),
            denom: HashMap::new(),
            seen: HashMap::new(),
            offline: HashSet::new(),
            outbox: Vec::new(),
            last_prune: 0,
        };
        e.load(db, now)?;
        let firing = e.alerts.values().filter(|a| a.firing).count();
        crate::log!(INFO, "alert", "engine ready: {} rules ({}), {} conditions, {} firing alerts, {} active silences", e.rules.len(), if from_file { "rules file" } else { "built-in defaults" }, e.conds.len(), firing, store::active_silences(db, now).len());
        Ok(e)
    }

    fn rule_idx(&self, id: &str) -> Option<usize> {
        self.rules.iter().position(|r| r.id == id)
    }

    fn load(&mut self, db: &Connection, now: i64) -> rusqlite::Result<()> {
        // conditions
        type CondRow = (String, String, String, String, i64, Option<i64>, Option<f64>, Option<String>, i64, Option<String>);
        let mut st = db.prepare("SELECT key, rule_id, labels, state, since, resolve_since, value, trigger, delayed, selector FROM alert_conditions")?;
        let rows: Vec<CondRow> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?
            .collect::<Result<_, _>>()?;
        drop(st);
        for (key, rule_id, labels, state, since, resolve_since, value, trigger, delayed, selector) in rows {
            let labels = labels_from_json(&labels);
            // A condition survives a reload only if its rule still exists, still watches the same
            // thing, and its matchers / group_by still cover the label set. Otherwise it is dropped:
            // pending ones silently, firing ones resolve their alert below with reason `rule_changed`.
            let why = match self.rule_idx(&rule_id).map(|i| &self.rules[i]) {
                None => Some("rule removed".to_string()),
                Some(r) if selector.as_deref().is_some_and(|s| s != r.selector()) => Some(format!("selector changed to {}", r.selector())),
                Some(r) if !r.covers(&labels) => Some("matchers no longer cover the labels".to_string()),
                Some(_) => None,
            };
            if let Some(why) = why {
                db.execute("DELETE FROM alert_conditions WHERE key = ?1", [&key])?;
                crate::log!(INFO, "alert", "dropped {state} condition {rule_id} {}: {why}", show(&labels));
                continue;
            }
            let state = if state == "firing" { CondState::Firing } else { CondState::Pending };
            let trigger = trigger.and_then(|t| serde_json::from_str(&t).ok());
            let selector = selector.or_else(|| self.rule_idx(&rule_id).map(|i| self.rules[i].selector()));
            let c = Cond { rule_id, selector, labels, state, since, resolve_since, value, trigger, delayed: delayed != 0 };
            Self::save_cond(db, &key, &c);
            self.conds.insert(key, c);
        }
        // alerts
        let mut st = db.prepare(
            "SELECT fingerprint, rule_id, labels, state, severity, summary, started_at, resolved_at, last_notified_at, notified_severity,
                    due_since, acked_by, acked_at, value, trigger, delayed, members FROM alerts",
        )?;
        let alerts: Vec<Alert> = st
            .query_map([], |r| {
                Ok(Alert {
                    fp: r.get(0)?,
                    name: r.get(1)?,
                    labels: labels_from_json(&r.get::<_, String>(2)?),
                    firing: r.get::<_, String>(3)? == "firing",
                    severity: Severity::from_i64(r.get(4)?),
                    summary: r.get(5)?,
                    started_at: r.get(6)?,
                    resolved_at: r.get(7)?,
                    last_notified_at: r.get(8)?,
                    notified_severity: r.get::<_, Option<i64>>(9)?.map(Severity::from_i64),
                    due_since: r.get(10)?,
                    acked_by: r.get(11)?,
                    acked_at: r.get(12)?,
                    value: r.get(13)?,
                    trigger: r.get::<_, Option<String>>(14)?.and_then(|t| serde_json::from_str(&t).ok()),
                    delayed: r.get::<_, i64>(15)? != 0,
                    members: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or_default(),
                })
            })?
            .collect::<Result<_, _>>()?;
        drop(st);
        for a in alerts {
            self.alerts.insert(a.fp.clone(), a);
        }
        // Re-derive every alert from the surviving conditions: a firing alert left without firing
        // members (rule removed, narrowed, moved to another alert name) resolves with reason
        // `rule_changed`; one that keeps any firing member stays firing (severity = remaining max).
        // A firing condition whose rule now names another alert opens that alert.
        let mut keys: Vec<(String, Labels)> = self.alerts.values().filter(|a| a.firing).map(|a| (a.name.clone(), a.labels.clone())).collect();
        for c in self.conds.values().filter(|c| c.state == CondState::Firing) {
            if let Some(i) = self.rule_idx(&c.rule_id) {
                keys.push((self.rules[i].alert.clone(), c.labels.clone()));
            }
        }
        keys.sort();
        keys.dedup();
        let mut out = Vec::new();
        for (name, labels) in keys {
            self.refresh_alert_why(db, &name, &labels, now, None, false, RESOLVED_RULE_CHANGED, &mut out);
        }
        self.outbox.extend(out);
        // absence watch list: restart the clock for every known key (hub downtime is not silence)
        let mut st = db.prepare("SELECT rule_id, key, labels FROM alert_seen")?;
        let seen: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        drop(st);
        for (rule_id, key, labels) in seen {
            match self.rule_idx(&rule_id) {
                Some(i) => {
                    self.seen.insert((i, key), (labels_from_json(&labels), now));
                }
                None => {
                    db.execute("DELETE FROM alert_seen WHERE rule_id = ?1", [&rule_id])?;
                }
            }
        }
        let mut st = db.prepare("SELECT node FROM alert_offline_nodes")?;
        self.offline = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        Ok(())
    }

    // ---- persistence helpers -------------------------------------------------------------

    fn save_cond(db: &Connection, key: &str, c: &Cond) {
        let r = db.execute(
            "INSERT OR REPLACE INTO alert_conditions (key, rule_id, labels, state, since, resolve_since, value, trigger, delayed, selector)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                key,
                c.rule_id,
                labels_json(&c.labels).to_string(),
                if c.state == CondState::Firing { "firing" } else { "pending" },
                c.since,
                c.resolve_since,
                c.value.filter(|v| v.is_finite()),
                c.trigger.as_ref().map(|t| t.to_string()),
                c.delayed as i64,
                c.selector
            ],
        );
        if let Err(e) = r {
            crate::log!(ERROR, "alert", "save condition {}: {e}", c.rule_id);
        }
    }

    fn delete_cond(db: &Connection, key: &str) {
        if let Err(e) = db.execute("DELETE FROM alert_conditions WHERE key = ?1", [key]) {
            crate::log!(ERROR, "alert", "delete condition: {e}");
        }
    }

    fn save_alert(db: &Connection, a: &Alert) {
        let r = db.execute(
            "INSERT OR REPLACE INTO alerts (fingerprint, rule_id, labels, state, severity, summary, started_at, resolved_at,
               last_notified_at, notified_severity, due_since, acked_by, acked_at, value, trigger, delayed, members)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                a.fp,
                a.name,
                labels_json(&a.labels).to_string(),
                if a.firing { "firing" } else { "resolved" },
                a.severity.as_i64(),
                a.summary,
                a.started_at,
                a.resolved_at,
                a.last_notified_at,
                a.notified_severity.map(Severity::as_i64),
                a.due_since,
                a.acked_by,
                a.acked_at,
                a.value.filter(|v| v.is_finite()),
                a.trigger.as_ref().map(|t| t.to_string()),
                a.delayed as i64,
                serde_json::to_string(&a.members).unwrap_or_else(|_| "[]".into())
            ],
        );
        if let Err(e) = r {
            crate::log!(ERROR, "alert", "save alert {}: {e}", a.fp);
        }
    }

    // ---- events ----------------------------------------------------------------------------

    /// A stored event (has `seq`). Returns derived events (`alert.fired`, `alert.resolved`, `resource.*`, ...).
    pub fn on_event(&mut self, db: &rusqlite::Connection, ev: &Event) -> Vec<Event> {
        self.on_event_at(db, ev, now_ms())
    }

    pub(crate) fn on_event_at(&mut self, db: &Connection, ev: &Event, now: i64) -> Vec<Event> {
        let mut out = Vec::new();
        // The engine's own notifications never feed rules (no loops).
        if ev.ty.starts_with("alert.") {
            return out;
        }
        let ev_ms = ev.time_ms().unwrap_or(now).min(now);
        let delayed = ev_ms < now - DELAYED_MS;
        let trig = json!({"id": ev.id, "seq": ev.seq, "type": ev.ty});
        if let Some(n) = ev.node.as_deref() {
            if ev.ty == "node.offline" && self.offline.insert(n.to_string()) {
                let _ = db.execute("INSERT OR IGNORE INTO alert_offline_nodes (node, since) VALUES (?1, ?2)", params![n, ev_ms]);
            } else if ev.ty == "node.online" {
                self.set_online(db, n);
            }
        }
        for i in 0..self.rules.len() {
            let rule = self.rules[i].clone();
            match &rule.kind {
                RuleKind::EventState { open, resolve, for_ms, group_by } => {
                    let is_open = open.iter().any(|p| glob(p, &ev.ty));
                    let is_resolve = !is_open && resolve.iter().any(|p| glob(p, &ev.ty));
                    if !is_open && !is_resolve {
                        continue;
                    }
                    let labels = event_labels(ev, group_by);
                    let key = cond_key(&rule.id, &labels);
                    if is_open {
                        if self.conds.contains_key(&key) {
                            continue; // already open: a repeat of the same state, not a new alert
                        }
                        let state = if now - ev_ms >= *for_ms { CondState::Firing } else { CondState::Pending };
                        let c = Cond { selector: Some(rule.selector()), rule_id: rule.id.clone(), labels: labels.clone(), state, since: ev_ms, resolve_since: None, value: None, trigger: Some(trig.clone()), delayed };
                        Self::save_cond(db, &key, &c);
                        self.conds.insert(key, c);
                        if state == CondState::Firing {
                            self.refresh_alert(db, &rule.alert, &labels, now, Some(trig.clone()), delayed, &mut out);
                        } else {
                            crate::log!(DEBUG, "alert", "{} pending {}", rule.id, show(&labels));
                        }
                    } else if let Some(c) = self.conds.remove(&key) {
                        Self::delete_cond(db, &key);
                        if c.state == CondState::Firing {
                            self.refresh_alert(db, &rule.alert, &labels, now, Some(trig.clone()), delayed, &mut out);
                        }
                    }
                }
                RuleKind::EventCount { types, count, window_ms, group_by } => {
                    if !types.iter().any(|p| glob(p, &ev.ty)) {
                        continue;
                    }
                    let labels = event_labels(ev, group_by);
                    let n = count_events(db, types, group_by, &labels, now - window_ms);
                    let key = cond_key(&rule.id, &labels);
                    if let Some(c) = self.conds.get_mut(&key) {
                        c.value = Some(n as f64);
                    } else if n >= *count as i64 {
                        let c = Cond { selector: Some(rule.selector()), rule_id: rule.id.clone(), labels: labels.clone(), state: CondState::Firing, since: ev_ms, resolve_since: None, value: Some(n as f64), trigger: Some(trig.clone()), delayed };
                        Self::save_cond(db, &key, &c);
                        self.conds.insert(key, c);
                        self.refresh_alert(db, &rule.alert, &labels, now, Some(trig.clone()), delayed, &mut out);
                    }
                }
                RuleKind::Absence { target: AbsenceTarget::Events(types), group_by, .. } => {
                    if types.iter().any(|p| glob(p, &ev.ty)) {
                        let labels = event_labels(ev, group_by);
                        self.saw(db, i, labels, now, Some(trig.clone()), &mut out);
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn set_online(&mut self, db: &Connection, node: &str) {
        if self.offline.remove(node) {
            let _ = db.execute("DELETE FROM alert_offline_nodes WHERE node = ?1", [node]);
        }
    }

    /// Absence bookkeeping: data arrived for (rule, labels).
    fn saw(&mut self, db: &Connection, ri: usize, labels: Labels, now: i64, trig: Option<Value>, out: &mut Vec<Event>) {
        let k = canon(&labels);
        let rule = &self.rules[ri];
        let (rule_id, alert) = (rule.id.clone(), rule.alert.clone());
        match self.seen.get_mut(&(ri, k.clone())) {
            Some(slot) => slot.1 = now,
            None => {
                let _ = db.execute(
                    "INSERT OR IGNORE INTO alert_seen (rule_id, key, labels) VALUES (?1, ?2, ?3)",
                    params![rule_id, k, labels_json(&labels).to_string()],
                );
                self.seen.insert((ri, k), (labels.clone(), now));
            }
        }
        let key = cond_key(&rule_id, &labels);
        if self.conds.remove(&key).is_some() {
            Self::delete_cond(db, &key);
            self.refresh_alert(db, &alert, &labels, now, trig, false, out);
        }
    }

    // ---- frames ----------------------------------------------------------------------------

    /// A live (non-replayed) frame from `node`. `values[i]` belongs to `columns[i]`; NaN = missing.
    pub fn on_frame(&mut self, db: &rusqlite::Connection, node: &str, ts_ms: i64, columns: &[Series], values: &[f32]) -> Vec<Event> {
        self.on_frame_at(db, node, ts_ms, columns, values)
    }

    /// Threshold windows run on the frame's own timestamps.
    pub(crate) fn on_frame_at(&mut self, db: &Connection, node: &str, ts: i64, columns: &[Series], values: &[f32]) -> Vec<Event> {
        let mut out = Vec::new();
        self.set_online(db, node);
        let val = |i: usize| values.get(i).map(|v| *v as f64).filter(|v| v.is_finite());
        for (i, c) in columns.iter().enumerate() {
            if self.denominators.contains(&c.name)
                && let Some(v) = val(i)
            {
                self.denom.insert(format!("{node}\u{1f}{}", c.key()), v);
            }
        }
        for ri in 0..self.rules.len() {
            if matches!(self.rules[ri].kind, RuleKind::Absence { target: AbsenceTarget::Frames, .. }) {
                self.saw(db, ri, vec![("node".to_string(), node.to_string())], ts, None, &mut out);
            }
        }
        for (ci, c) in columns.iter().enumerate() {
            let Some(idxs) = self.by_metric.get(&c.name).cloned() else { continue };
            let Some(raw) = val(ci) else { continue };
            for ri in idxs {
                let RuleKind::Threshold(t) = &self.rules[ri].kind else { continue };
                let ok = t.matchers.iter().all(|(k, pat)| {
                    if k == "node" {
                        glob(pat, node)
                    } else {
                        c.labels.iter().any(|(lk, lv)| lk == k && glob(pat, lv))
                    }
                });
                if !ok {
                    // A condition left over for a series the rule no longer selects (rules narrowed
                    // after it opened) would otherwise sit pending/firing forever.
                    if !self.conds.is_empty() {
                        let mut labels: Labels = c.labels.clone();
                        labels.push(("node".into(), node.into()));
                        labels.sort();
                        let key = cond_key(&self.rules[ri].id, &labels);
                        if self.conds.contains_key(&key) {
                            self.drop_condition(db, &key, ts, &mut out);
                        }
                    }
                    continue;
                }
                let v = match &t.divide_by {
                    None => raw,
                    Some(d) => {
                        let s = Series { name: d.clone(), labels: c.labels.clone(), unit: String::new(), kind: c.kind };
                        match self.denom.get(&format!("{node}\u{1f}{}", s.key())) {
                            Some(den) if *den > 0.0 => raw / den,
                            _ => continue,
                        }
                    }
                };
                let window = t.window_ms;
                let bkey = format!("{ri}\u{1f}{node}\u{1f}{}", c.key());
                let buf = self.bufs.entry(bkey.clone()).or_default();
                if buf.back().is_some_and(|(bt, _)| *bt >= ts) {
                    continue; // out of order or duplicate frame
                }
                buf.push_back((ts, v));
                if window == 0 {
                    while buf.len() > 1 {
                        buf.pop_front();
                    }
                } else {
                    while buf.front().is_some_and(|(bt, _)| *bt <= ts - window) {
                        buf.pop_front();
                    }
                }
                let mut labels: Labels = c.labels.clone();
                labels.push(("node".into(), node.into()));
                labels.sort();
                self.eval_threshold(db, ri, &bkey, labels, ts, &mut out);
            }
        }
        out
    }

    fn eval_threshold(&mut self, db: &Connection, ri: usize, bkey: &str, labels: Labels, ts: i64, out: &mut Vec<Event>) {
        let rule = self.rules[ri].clone();
        let RuleKind::Threshold(t) = &rule.kind else { return };
        let Some(buf) = self.bufs.get(bkey) else { return };
        let (Some(first), Some(last)) = (buf.front(), buf.back()) else { return };
        // A window is judged only once it is (mostly) covered: a fresh series or one sample after a gap
        // must not decide a 10-minute average.
        if t.window_ms > 0 && (last.0 - first.0) < t.window_ms * 3 / 4 {
            return;
        }
        let fire_v = aggregate(buf, t.agg);
        let res_v = aggregate(buf, t.resolve_agg);
        let cond_true = t.op.holds(fire_v, t.value);
        let resolve_true = !t.op.holds(res_v, t.resolve_value);
        let key = cond_key(&rule.id, &labels);
        let state = self.conds.get(&key).map(|c| c.state);
        match state {
            None if cond_true => {
                let c = Cond { selector: Some(rule.selector()), rule_id: rule.id.clone(), labels: labels.clone(), state: CondState::Pending, since: ts, resolve_since: None, value: Some(fire_v), trigger: None, delayed: false };
                self.conds.insert(key.clone(), c);
                if t.for_ms == 0 {
                    self.fire_threshold(db, &rule, &key, fire_v, ts, out);
                } else {
                    Self::save_cond(db, &key, &self.conds[&key]);
                    crate::log!(DEBUG, "alert", "{} pending {} value {fire_v}", rule.id, show(&labels));
                }
            }
            None => {}
            Some(CondState::Pending) => {
                if !cond_true {
                    self.conds.remove(&key);
                    Self::delete_cond(db, &key);
                    crate::log!(DEBUG, "alert", "{} back to inactive {}", rule.id, show(&labels));
                } else if ts - self.conds[&key].since >= t.for_ms {
                    self.fire_threshold(db, &rule, &key, fire_v, ts, out);
                } else if let Some(c) = self.conds.get_mut(&key) {
                    c.value = Some(fire_v);
                }
            }
            Some(CondState::Firing) => {
                let c = self.conds.get_mut(&key).expect("present");
                c.value = Some(fire_v);
                if !resolve_true {
                    if c.resolve_since.take().is_some() {
                        Self::save_cond(db, &key, c);
                    }
                    return;
                }
                let rs = *c.resolve_since.get_or_insert(ts);
                if ts - rs < t.resolve_for_ms {
                    Self::save_cond(db, &key, c);
                    return;
                }
                let c = self.conds.remove(&key).expect("present");
                Self::delete_cond(db, &key);
                let fp = fingerprint(&rule.alert, &labels);
                let mut ev = new_event("resource.recovered", Severity::Info, ts);
                set_scope(&mut ev, &labels);
                ev.correlationid = Some(fp);
                ev.data = json!({
                    "rule": rule.id, "alert": rule.alert, "metric": t.metric, "labels": labels_json(&labels),
                    "value": finite(res_v), "agg": t.resolve_agg.as_str(), "window_s": t.window_ms / 1000,
                    "resolve_threshold": t.resolve_value, "since": rfc3339(c.since),
                });
                let trig = json!({"id": ev.id, "type": ev.ty});
                out.push(ev);
                crate::log!(INFO, "alert", "{} recovered {} value {res_v}", rule.id, show(&labels));
                self.refresh_alert(db, &rule.alert, &labels, ts, Some(trig), false, out);
            }
        }
    }

    fn fire_threshold(&mut self, db: &Connection, rule: &Rule, key: &str, v: f64, ts: i64, out: &mut Vec<Event>) {
        let RuleKind::Threshold(t) = &rule.kind else { return };
        let labels = self.conds[key].labels.clone();
        let fp = fingerprint(&rule.alert, &labels);
        let mut ev = new_event("resource.threshold", rule.severity, ts);
        set_scope(&mut ev, &labels);
        ev.correlationid = Some(fp);
        ev.data = json!({
            "rule": rule.id, "alert": rule.alert, "summary": rule.summary, "metric": t.metric,
            "divide_by": t.divide_by, "labels": labels_json(&labels), "value": finite(v), "op": t.op.as_str(),
            "threshold": t.value, "agg": t.agg.as_str(), "window_s": t.window_ms / 1000, "for_s": t.for_ms / 1000,
        });
        let trig = json!({"id": ev.id, "type": ev.ty});
        out.push(ev);
        let c = self.conds.get_mut(key).expect("present");
        c.state = CondState::Firing;
        c.value = Some(v);
        c.trigger = Some(trig.clone());
        Self::save_cond(db, key, c);
        crate::log!(INFO, "alert", "{} threshold crossed {} value {v} {} {}", rule.id, show(&labels), t.op.as_str(), t.value);
        self.refresh_alert(db, &rule.alert, &labels, ts, Some(trig), false, out);
    }

    /// Drops a condition its rule no longer covers: pending silently, firing resolves the alert
    /// (if no other member keeps it firing) with reason `rule_changed`.
    fn drop_condition(&mut self, db: &Connection, key: &str, now: i64, out: &mut Vec<Event>) {
        let Some(c) = self.conds.remove(key) else { return };
        Self::delete_cond(db, key);
        crate::log!(INFO, "alert", "dropped {:?} condition {} {}: no longer covered by the rule", c.state, c.rule_id, show(&c.labels));
        if c.state == CondState::Firing
            && let Some(i) = self.rule_idx(&c.rule_id)
        {
            let alert = self.rules[i].alert.clone();
            self.refresh_alert_why(db, &alert, &c.labels, now, None, false, RESOLVED_RULE_CHANGED, out);
        }
    }

    // ---- alert layer -----------------------------------------------------------------------

    /// Recomputes the alert (name, labels) from its member conditions.
    #[allow(clippy::too_many_arguments)]
    fn refresh_alert(&mut self, db: &Connection, name: &str, labels: &Labels, now: i64, trigger: Option<Value>, delayed: bool, out: &mut Vec<Event>) {
        self.refresh_alert_why(db, name, labels, now, trigger, delayed, RESOLVED_CLEARED, out)
    }

    /// `refresh_alert` with the reason recorded if this resolves the alert (`data.reason`).
    #[allow(clippy::too_many_arguments)]
    fn refresh_alert_why(&mut self, db: &Connection, name: &str, labels: &Labels, now: i64, trigger: Option<Value>, delayed: bool, reason: &str, out: &mut Vec<Event>) {
        let fp = fingerprint(name, labels);
        let mut best: Option<(Severity, usize, Option<f64>)> = None;
        let mut members = Vec::new();
        for (i, r) in self.rules.iter().enumerate() {
            if r.alert != name {
                continue;
            }
            if let Some(c) = self.conds.get(&cond_key(&r.id, labels))
                && c.state == CondState::Firing
            {
                members.push(r.id.clone());
                if best.is_none_or(|(s, _, _)| r.severity > s) {
                    best = Some((r.severity, i, c.value));
                }
            }
        }
        match best {
            Some((sev, ri, value)) => {
                let summary = self.rules[ri].summary.clone();
                match self.alerts.get_mut(&fp) {
                    Some(a) if a.firing => {
                        let before = a.severity;
                        a.severity = sev;
                        a.summary = summary;
                        a.value = value;
                        a.members = members;
                        Self::save_alert(db, a);
                        if sev != before {
                            store::history(db, &fp, now, if sev > before { "escalated" } else { "deescalated" }, Some(sev.as_i64()), &json!({"from": before}));
                            crate::log!(INFO, "alert", "{name} {fp} severity {before:?} -> {sev:?}");
                        }
                    }
                    _ => {
                        let a = Alert {
                            fp: fp.clone(),
                            name: name.to_string(),
                            labels: labels.clone(),
                            firing: true,
                            severity: sev,
                            summary,
                            started_at: now,
                            resolved_at: None,
                            last_notified_at: None,
                            notified_severity: None,
                            due_since: Some(now),
                            acked_by: None,
                            acked_at: None,
                            value,
                            trigger,
                            delayed,
                            members,
                        };
                        Self::save_alert(db, &a);
                        store::history(db, &fp, now, "firing", Some(sev.as_i64()), &json!({"labels": labels_json(labels), "trigger": a.trigger, "delayed": delayed}));
                        crate::log!(INFO, "alert", "{name} firing {} ({sev:?}, fp {fp}{})", show(labels), if delayed { ", delayed" } else { "" });
                        self.alerts.insert(fp, a);
                    }
                }
            }
            None => {
                let Some(a) = self.alerts.get_mut(&fp) else { return };
                if !a.firing {
                    return;
                }
                a.firing = false;
                a.resolved_at = Some(now);
                a.due_since = None;
                Self::save_alert(db, a);
                store::history(db, &fp, now, "resolved", Some(a.severity.as_i64()), &json!({"trigger": trigger, "reason": reason}));
                let notified = a.last_notified_at.is_some();
                crate::log!(INFO, "alert", "{name} resolved {} ({reason}, fp {fp}{})", show(labels), if notified { "" } else { ", never notified: no alert.resolved" });
                // A resolve is announced only for an alert that was announced (closes the loop even if a
                // silence started in between); one that resolved inside group_wait or while silenced stays quiet.
                if notified {
                    let a = a.clone();
                    let mut ev = new_event("alert.resolved", Severity::Info, now);
                    set_scope(&mut ev, &a.labels);
                    ev.correlationid = Some(a.fp.clone());
                    let mut d = alert_json(&a);
                    d["resolved_by"] = trigger.unwrap_or(Value::Null);
                    d["reason"] = json!(reason);
                    d["duration_s"] = json!((now - a.started_at) / 1000);
                    ev.data = d;
                    out.push(ev);
                }
            }
        }
    }

    /// Called every 5 s: `for` durations, absence rules, repeat intervals, group_wait flushes.
    pub fn tick(&mut self, db: &rusqlite::Connection, now_ms: i64) -> Vec<Event> {
        self.tick_at(db, now_ms)
    }

    fn tick_at(&mut self, db: &Connection, now: i64) -> Vec<Event> {
        let mut out = std::mem::take(&mut self.outbox);
        // pending event_state conditions whose `for` elapsed
        let keys: Vec<String> = self.conds.iter().filter(|(_, c)| c.state == CondState::Pending).map(|(k, _)| k.clone()).collect();
        for key in keys {
            let c = self.conds[&key].clone();
            let Some(ri) = self.rule_idx(&c.rule_id) else { continue };
            let rule = self.rules[ri].clone();
            if let RuleKind::EventState { for_ms, .. } = rule.kind
                && now - c.since >= for_ms
            {
                let cm = self.conds.get_mut(&key).expect("present");
                cm.state = CondState::Firing;
                Self::save_cond(db, &key, cm);
                self.refresh_alert(db, &rule.alert, &c.labels, now, c.trigger.clone(), c.delayed, &mut out);
            }
        }
        // event_count conditions resolve once the window no longer holds `count` events
        let keys: Vec<String> = self.conds.keys().cloned().collect();
        for key in keys {
            let c = self.conds[&key].clone();
            let Some(ri) = self.rule_idx(&c.rule_id) else { continue };
            let rule = self.rules[ri].clone();
            if let RuleKind::EventCount { types, count, window_ms, group_by } = &rule.kind {
                let n = count_events(db, types, group_by, &c.labels, now - window_ms);
                if n < *count as i64 {
                    self.conds.remove(&key);
                    Self::delete_cond(db, &key);
                    self.refresh_alert(db, &rule.alert, &c.labels, now, None, false, &mut out);
                } else if let Some(cm) = self.conds.get_mut(&key) {
                    cm.value = Some(n as f64);
                }
            }
        }
        // absence
        let seen: Vec<((usize, String), (Labels, i64))> = self.seen.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for ((ri, slot_key), (labels, last)) in seen {
            let rule = self.rules[ri].clone();
            let RuleKind::Absence { for_ms, skip_offline, .. } = rule.kind else { continue };
            if skip_offline && label(&labels, "node").is_some_and(|n| self.offline.contains(n)) {
                // Offline time is not silence: keep restarting the absence clock while the node is
                // offline, so a node that comes back online gets the full `for` window for its
                // next frame instead of firing immediately on the last frame from before it left.
                if let Some(slot) = self.seen.get_mut(&(ri, slot_key)) {
                    slot.1 = now;
                }
                continue;
            }
            let key = cond_key(&rule.id, &labels);
            if now - last >= for_ms && !self.conds.contains_key(&key) {
                let c = Cond { selector: Some(rule.selector()), rule_id: rule.id.clone(), labels: labels.clone(), state: CondState::Firing, since: last, resolve_since: None, value: Some(((now - last) / 1000) as f64), trigger: None, delayed: false };
                Self::save_cond(db, &key, &c);
                self.conds.insert(key, c);
                self.refresh_alert(db, &rule.alert, &labels, now, None, false, &mut out);
            }
        }
        self.flush(db, now, &mut out);
        if now - self.last_prune >= PRUNE_EVERY_MS {
            self.last_prune = now;
            self.prune(db, now);
        }
        out
    }

    /// Decides which firing alerts need a notification and emits one `alert.fired` per node group
    /// once the group's oldest due alert has waited `group_wait`.
    fn flush(&mut self, db: &Connection, now: i64, out: &mut Vec<Event>) {
        let silences = store::active_silences(db, now);
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for a in self.alerts.values_mut().filter(|a| a.firing) {
            let silenced = silences.iter().any(|s| s.matches_alert(&a.fp, &a.name, &a.members, &a.labels));
            let needs = !silenced
                && match a.last_notified_at {
                    None => true,
                    Some(last) => a.notified_severity.is_none_or(|n| n < a.severity) || (a.acked_by.is_none() && now - last >= REPEAT_INTERVAL_MS),
                };
            let before = a.due_since;
            if needs && a.due_since.is_none() {
                a.due_since = Some(now);
            } else if !needs {
                a.due_since = None;
            }
            if before != a.due_since {
                Self::save_alert(db, a);
            }
            if a.due_since.is_some() {
                groups.entry(label(&a.labels, "node").unwrap_or("").to_string()).or_default().push(a.fp.clone());
            }
        }
        for (node, fps) in groups {
            let earliest = fps.iter().filter_map(|f| self.alerts[f].due_since).min().unwrap_or(now);
            if earliest + GROUP_WAIT_MS > now {
                continue;
            }
            let mut items: Vec<Alert> = fps.iter().map(|f| self.alerts[f].clone()).collect();
            items.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.started_at.cmp(&b.started_at)).then(a.fp.cmp(&b.fp)));
            let notice = |a: &Alert| match (a.last_notified_at, a.notified_severity) {
                (None, _) => "new",
                (Some(_), Some(n)) if n < a.severity => "escalated",
                (Some(_), None) => "escalated",
                _ => "repeat",
            };
            let primary = &items[0];
            let mut ev = new_event("alert.fired", primary.severity, now);
            if !node.is_empty() {
                ev.node = Some(node.clone());
            }
            if items.len() == 1
                && let Some(s) = label(&primary.labels, "service")
            {
                ev = ev.service(s);
            }
            ev.correlationid = Some(primary.fp.clone());
            let list: Vec<Value> = items
                .iter()
                .map(|a| {
                    let mut j = alert_json(a);
                    j["notice"] = json!(notice(a));
                    if let Some(n) = a.notified_severity.filter(|n| *n < a.severity) {
                        j["escalated_from"] = json!(n);
                    }
                    j
                })
                .collect();
            let mut data = list[0].clone();
            data["count"] = json!(items.len());
            data["alerts"] = Value::Array(list);
            ev.data = data;
            crate::log!(INFO, "alert", "alert.fired node {node:?}: {} alert(s), primary {} {} ({})", items.len(), primary.name, primary.fp, notice(primary));
            for it in &items {
                let n = notice(it);
                let a = self.alerts.get_mut(&it.fp).expect("present");
                a.last_notified_at = Some(now);
                a.notified_severity = Some(a.severity);
                a.due_since = None;
                Self::save_alert(db, a);
                store::history(db, &it.fp, now, "notified", Some(it.severity.as_i64()), &json!({"notice": n, "event": ev.id}));
            }
            out.push(ev);
        }
    }

    fn prune(&mut self, db: &Connection, now: i64) {
        let h = db.execute("DELETE FROM alert_history WHERE time_ms < ?1", [now - store::HISTORY_KEEP_MS]).unwrap_or(0);
        let a = db.execute("DELETE FROM alerts WHERE state = 'resolved' AND resolved_at < ?1", [now - RESOLVED_KEEP_MS]).unwrap_or(0);
        let s = db.execute("DELETE FROM silences WHERE expires_at < ?1", [now - RESOLVED_KEEP_MS]).unwrap_or(0);
        self.alerts.retain(|_, a| a.firing || a.resolved_at.is_none_or(|r| r >= now - RESOLVED_KEEP_MS));
        if h + a + s > 0 {
            crate::log!(INFO, "alert", "pruned {h} history rows, {a} resolved alerts, {s} expired silences");
        }
    }

    // ---- API -------------------------------------------------------------------------------

    /// For `GET /v1/alerts` (JSON array of current alerts, firing first).
    pub fn list(&self, db: &rusqlite::Connection) -> serde_json::Value {
        self.list_at(db, now_ms())
    }

    pub(crate) fn list_at(&self, db: &Connection, now: i64) -> Value {
        let silences = store::active_silences(db, now);
        let mut firing: Vec<&Alert> = self.alerts.values().filter(|a| a.firing).collect();
        firing.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.started_at.cmp(&b.started_at)));
        let mut out = Vec::new();
        for a in firing {
            let mut j = alert_json(a);
            let sil: Vec<&str> = silences.iter().filter(|s| s.matches_alert(&a.fp, &a.name, &a.members, &a.labels)).map(|s| s.id.as_str()).collect();
            if !sil.is_empty() {
                j["state"] = json!("silenced");
                j["silenced_by"] = json!(sil);
            }
            out.push(j);
        }
        let mut pending: Vec<&Cond> = self.conds.values().filter(|c| c.state == CondState::Pending).collect();
        pending.sort_by_key(|c| c.since);
        for c in pending {
            let Some(r) = self.rule_idx(&c.rule_id).map(|i| &self.rules[i]) else { continue };
            out.push(json!({
                "fingerprint": fingerprint(&r.alert, &c.labels), "rule": r.alert, "rules": [r.id], "labels": labels_json(&c.labels),
                "severity": r.severity, "state": "pending", "summary": r.summary, "pending_since": rfc3339(c.since),
                "value": c.value.and_then(finite),
            }));
        }
        let mut resolved: Vec<&Alert> = self.alerts.values().filter(|a| !a.firing && a.resolved_at.is_some_and(|r| r >= now - RESOLVED_LIST_MS)).collect();
        resolved.sort_by(|a, b| b.resolved_at.cmp(&a.resolved_at));
        out.extend(resolved.into_iter().map(alert_json));
        Value::Array(out)
    }

    /// `POST /v1/silences` body; returns the stored silence (with id).
    pub fn silence_add(&mut self, db: &rusqlite::Connection, body: &serde_json::Value) -> Result<serde_json::Value, String> {
        self.silence_add_at(db, body, now_ms())
    }

    pub(crate) fn silence_add_at(&mut self, db: &Connection, body: &Value, now: i64) -> Result<Value, String> {
        let s = store::silence_add(db, body, now)?;
        crate::log!(INFO, "alert", "silence {} added until {} by {:?}: {:?}", s.id, rfc3339(s.expires_at), s.created_by, s.matchers);
        Ok(s.json(now))
    }

    /// Is an operation on these labels (e.g. `[("node", "mini"), ("service", "asr")]`) inside an
    /// active silence (maintenance window)? A silence applies when each of its matchers names one of
    /// the given labels and matches it, so a `node=mini` silence covers every service on mini.
    pub fn is_silenced(&self, db: &rusqlite::Connection, labels: &[(&str, &str)], now_ms: i64) -> bool {
        store::active_silences(db, now_ms).iter().any(|s| s.matches_labels(labels))
    }

    pub fn silence_list(&self, db: &rusqlite::Connection) -> serde_json::Value {
        let now = now_ms();
        Value::Array(store::silences(db).iter().filter(|s| s.expires_at > now).map(|s| s.json(now)).collect())
    }

    pub fn silence_delete(&mut self, db: &rusqlite::Connection, id: &str) -> Result<(), String> {
        let n = db.execute("DELETE FROM silences WHERE id = ?1", [id]).map_err(|e| format!("delete silence: {e}"))?;
        if n == 0 {
            return Err(format!("no silence {id}"));
        }
        crate::log!(INFO, "alert", "silence {id} deleted");
        Ok(())
    }

    /// `POST /v1/alerts/<fingerprint>/ack`.
    pub fn ack(&mut self, db: &rusqlite::Connection, fingerprint: &str, by: &str) -> Result<serde_json::Value, String> {
        self.ack_at(db, fingerprint, by, now_ms())
    }

    pub(crate) fn ack_at(&mut self, db: &Connection, fp: &str, by: &str, now: i64) -> Result<Value, String> {
        let a = self.alerts.get_mut(fp).ok_or_else(|| format!("no alert {fp}"))?;
        if !a.firing {
            return Err(format!("alert {fp} is not firing"));
        }
        if a.acked_by.is_some() {
            return Ok(alert_json(a));
        }
        let by = sanitize_untrusted(by.trim(), 100);
        a.acked_by = Some(if by.is_empty() { "unknown".into() } else { by.clone() });
        a.acked_at = Some(now);
        Self::save_alert(db, a);
        store::history(db, fp, now, "acknowledged", Some(a.severity.as_i64()), &json!({"by": a.acked_by}));
        let mut ev = new_event("alert.acknowledged", Severity::Info, now);
        set_scope(&mut ev, &a.labels);
        ev.correlationid = Some(fp.to_string());
        ev.data = alert_json(a);
        self.outbox.push(ev);
        crate::log!(INFO, "alert", "alert {} {fp} acknowledged by {by:?}", a.name);
        Ok(alert_json(a))
    }
}

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

fn aggregate(buf: &VecDeque<(i64, f64)>, agg: Agg) -> f64 {
    match agg {
        Agg::Last => buf.back().map(|x| x.1).unwrap_or(f64::NAN),
        Agg::Max => buf.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max),
        Agg::Min => buf.iter().map(|x| x.1).fold(f64::INFINITY, f64::min),
        Agg::Avg => buf.iter().map(|x| x.1).sum::<f64>() / buf.len().max(1) as f64,
    }
}

fn new_event(ty: &str, sev: Severity, now: i64) -> Event {
    let mut e = Event::new(ty, SOURCE, sev);
    e.id = ulid(now);
    e.time = rfc3339(now);
    e
}

fn set_scope(ev: &mut Event, labels: &Labels) {
    if let Some(n) = label(labels, "node") {
        ev.node = Some(n.to_string());
    }
    if let Some(s) = label(labels, "service") {
        ev.service = Some(s.to_string());
        ev.subject = Some(format!("service/{s}"));
    }
}

fn alert_json(a: &Alert) -> Value {
    let mut links = json!({"alert": format!("/v1/alerts/{}", a.fp)});
    if let Some(s) = label(&a.labels, "service") {
        links["service"] = json!(format!("/v1/services/{s}"));
    }
    json!({
        "fingerprint": a.fp, "rule": a.name, "rules": a.members, "labels": labels_json(&a.labels),
        "severity": a.severity, "state": if a.firing { "firing" } else { "resolved" }, "summary": a.summary,
        "started_at": rfc3339(a.started_at), "resolved_at": a.resolved_at.map(rfc3339),
        "value": a.value.and_then(finite), "trigger": a.trigger, "delayed": a.delayed,
        "acked_by": a.acked_by, "acked_at": a.acked_at.map(rfc3339),
        "last_notified_at": a.last_notified_at.map(rfc3339), "links": links,
    })
}

/// Labels of an event for `group_by` (`data.<key>` becomes label `<key>`); missing fields are left out.
fn event_labels(ev: &Event, group_by: &[String]) -> Labels {
    let mut l = Labels::new();
    for f in group_by {
        let (k, v) = match f.as_str() {
            "node" => ("node", ev.node.clone()),
            "service" => ("service", ev.service.clone()),
            "source" => ("source", Some(ev.source.clone())),
            "subject" => ("subject", ev.subject.clone()),
            other => match other.strip_prefix("data.") {
                Some(k) => (
                    k,
                    match ev.data.get(k) {
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(Value::Number(n)) => Some(n.to_string()),
                        Some(Value::Bool(b)) => Some(b.to_string()),
                        _ => None,
                    },
                ),
                None => continue,
            },
        };
        if let Some(v) = v {
            l.push((k.to_string(), sanitize_untrusted(&v, 200)));
        }
    }
    l.sort();
    l
}

/// Events in hub.db matching `types` with `time_ms > since` and the same node/service as `labels`.
fn count_events(db: &Connection, types: &[String], group_by: &[String], labels: &Labels, since: i64) -> i64 {
    use rusqlite::types::Value as V;
    let mut sql = String::from("SELECT COUNT(*) FROM events WHERE time_ms > ?1 AND type NOT GLOB 'alert.*' AND (");
    let mut args: Vec<V> = vec![V::Integer(since)];
    for (i, t) in types.iter().enumerate() {
        if i > 0 {
            sql.push_str(" OR ");
        }
        args.push(V::Text(sql_glob(t)));
        sql.push_str(&format!("type GLOB ?{}", args.len()));
    }
    sql.push(')');
    for g in group_by {
        let col = match g.as_str() {
            "node" => "node",
            "service" => "service",
            _ => continue,
        };
        args.push(label(labels, col).map(|v| V::Text(v.to_string())).unwrap_or(V::Null));
        sql.push_str(&format!(" AND {col} IS ?{}", args.len()));
    }
    match db.query_row(&sql, rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0)) {
        Ok(n) => n,
        Err(e) => {
            crate::log!(WARN, "alert", "event count query failed: {e}");
            0
        }
    }
}
