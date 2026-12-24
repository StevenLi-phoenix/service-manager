//! Alert rules: kinds, TOML loading, built-in defaults (architecture §9).
//!
//! Rules file (TOML):
//! ```toml
//! defaults = true            # start from the built-in rules (default false: the file is the whole set)
//! disable = ["cpu-high"]     # drop rules by id (after merging)
//!
//! [[rule]]
//! id = "disk-avail-15g"
//! alert = "disk-full"        # rules with the same `alert` share one alert per label set (severity = max)
//! severity = "warning"
//! summary = "Less than 15 GiB free"
//! kind = "threshold"         # threshold | event_count | event_state | absence
//! metric = "node.fs.avail_bytes"
//! labels = { mount = "/Volumes/MiniSSD" }   # exact or glob matchers; `node` matches the node
//! op = "<"
//! value = 16106127360
//! for = "2m"
//! resolve_value = 17179869184
//! ```
//! A rule in the file with the id of a built-in rule replaces it.

use std::collections::HashMap;

use serde::Deserialize;

use crate::model::event::Severity;

pub const SECOND: i64 = 1000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Op {
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = ">=")]
    Ge,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = "<=")]
    Le,
}

impl Op {
    pub fn holds(self, a: f64, b: f64) -> bool {
        match self {
            Op::Gt => a > b,
            Op::Ge => a >= b,
            Op::Lt => a < b,
            Op::Le => a <= b,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::Lt => "<",
            Op::Le => "<=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agg {
    Avg,
    Max,
    Min,
    Last,
}

impl Agg {
    pub fn as_str(self) -> &'static str {
        match self {
            Agg::Avg => "avg",
            Agg::Max => "max",
            Agg::Min => "min",
            Agg::Last => "last",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Threshold {
    pub metric: String,
    /// Label matchers (value may contain `*`); key `node` matches the frame's node.
    pub matchers: Vec<(String, String)>,
    /// Ratio rules: the value is `metric / divide_by` (same labels, same node).
    pub divide_by: Option<String>,
    pub agg: Agg,
    pub window_ms: i64,
    pub op: Op,
    pub value: f64,
    pub for_ms: i64,
    /// Hysteresis: firing ends once `resolve_agg op resolve_value` stops holding for `resolve_for`.
    pub resolve_agg: Agg,
    pub resolve_value: f64,
    pub resolve_for_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AbsenceTarget {
    /// No metric frame from the node.
    Frames,
    /// No event of these types (grouped by `group_by`).
    Events(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuleKind {
    Threshold(Threshold),
    /// `count` events matching `types` within `window` (grouped by node/service).
    EventCount { types: Vec<String>, count: u32, window_ms: i64, group_by: Vec<String> },
    /// Open on `open`, resolve on `resolve`; fires once open for `for`.
    EventState { open: Vec<String>, resolve: Vec<String>, for_ms: i64, group_by: Vec<String> },
    /// Fires when a seen node/source has been silent for `for`.
    Absence { target: AbsenceTarget, for_ms: i64, skip_offline: bool, group_by: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub id: String,
    /// Alert name: rules sharing it share one alert per label set.
    pub alert: String,
    pub severity: Severity,
    pub summary: String,
    pub kind: RuleKind,
}

impl Rule {
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            RuleKind::Threshold(_) => "threshold",
            RuleKind::EventCount { .. } => "event_count",
            RuleKind::EventState { .. } => "event_state",
            RuleKind::Absence { .. } => "absence",
        }
    }

    /// What the rule watches, independent of thresholds and durations. A condition opened under a
    /// different selector (another metric, other event types) no longer belongs to this rule.
    /// Changing only `value`, `for`, severity or summary keeps existing conditions. Event-state rules
    /// grouped by `data.<key>` include that grouping: an event that closes a condition finds it by its
    /// labels, so one opened under another grouping could never be closed.
    pub fn selector(&self) -> String {
        match &self.kind {
            RuleKind::Threshold(t) => format!("threshold:{}/{}", t.metric, t.divide_by.as_deref().unwrap_or("")),
            RuleKind::EventCount { types, .. } => format!("event_count:{}", types.join(",")),
            RuleKind::EventState { open, resolve, group_by, .. } => {
                let mut s = format!("event_state:{}|{}", open.join(","), resolve.join(","));
                if group_by.iter().any(|g| g.starts_with("data.")) {
                    s.push_str(&format!("|{}", group_by.join(",")));
                }
                s
            }
            RuleKind::Absence { target: AbsenceTarget::Frames, .. } => "absence:frames".into(),
            RuleKind::Absence { target: AbsenceTarget::Events(t), .. } => format!("absence:events:{}", t.join(",")),
        }
    }

    /// Could this rule produce a condition with these labels? Threshold: every matcher matches
    /// (`node` against the node label) and the label set has a node. Event and absence rules: every
    /// label is one of the rule's `group_by` fields (`data.<key>` → `<key>`).
    pub fn covers(&self, labels: &[(String, String)]) -> bool {
        let get = |k: &str| labels.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str());
        match &self.kind {
            RuleKind::Threshold(t) => get("node").is_some() && t.matchers.iter().all(|(k, pat)| get(k).is_some_and(|v| glob(pat, v))),
            RuleKind::EventCount { group_by, .. } | RuleKind::EventState { group_by, .. } | RuleKind::Absence { group_by, .. } => {
                labels.iter().all(|(k, _)| group_by.iter().any(|g| g.strip_prefix("data.").unwrap_or(g) == k))
            }
        }
    }
}

/// `*` matches any run of characters (including dots); everything else is literal.
pub fn glob(pat: &str, s: &str) -> bool {
    if !pat.contains('*') {
        return pat == s;
    }
    let parts: Vec<&str> = pat.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !s.starts_with(first) || s.len() < first.len() + last.len() || !s.ends_with(last) {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// SQLite GLOB pattern equivalent to `glob` (escapes `?` and `[`).
pub fn sql_glob(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len());
    for c in pat.chars() {
        match c {
            '?' => out.push_str("[?]"),
            '[' => out.push_str("[[]"),
            _ => out.push(c),
        }
    }
    out
}

/// Parses `90`, `"90s"`, `"10m"`, `"12h"`, `"1d"`, `"500ms"` into milliseconds.
pub fn parse_duration(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, SECOND)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, MINUTE)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, HOUR)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 24 * HOUR)
    } else {
        (s, SECOND)
    };
    let v: f64 = num.trim().parse().map_err(|_| format!("bad duration {s:?} (use e.g. 30s, 10m, 12h)"))?;
    if !(v.is_finite() && v >= 0.0) {
        return Err(format!("bad duration {s:?}"));
    }
    Ok((v * mult as f64).round() as i64)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawDur {
    Secs(u64),
    Text(String),
}

impl RawDur {
    fn ms(&self) -> Result<i64, String> {
        match self {
            RawDur::Secs(n) => Ok(*n as i64 * SECOND),
            RawDur::Text(s) => parse_duration(s),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    defaults: bool,
    #[serde(default)]
    disable: Vec<String>,
    #[serde(default, rename = "rule")]
    rules: Vec<RawRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    id: String,
    kind: String,
    severity: Severity,
    #[serde(default)]
    alert: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    // threshold
    metric: Option<String>,
    #[serde(default)]
    labels: HashMap<String, String>,
    divide_by: Option<String>,
    agg: Option<Agg>,
    window: Option<RawDur>,
    op: Option<Op>,
    value: Option<f64>,
    #[serde(rename = "for")]
    for_: Option<RawDur>,
    resolve_agg: Option<Agg>,
    resolve_value: Option<f64>,
    resolve_for: Option<RawDur>,
    // event rules
    types: Option<Vec<String>>,
    count: Option<u32>,
    open: Option<Vec<String>>,
    resolve: Option<Vec<String>>,
    group_by: Option<Vec<String>>,
    // absence
    target: Option<String>,
    skip_offline: Option<bool>,
}

fn valid_rule_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

fn valid_group_field(f: &str) -> bool {
    matches!(f, "node" | "service" | "source" | "subject")
        || f.strip_prefix("data.").is_some_and(|k| !k.is_empty() && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
}

fn convert(r: RawRule) -> Result<Rule, String> {
    let id = r.id.clone();
    let e = |m: &str| format!("rule {id}: {m}");
    if !valid_rule_id(&r.id) {
        return Err(e("id must be 1-64 of [a-z0-9_-]"));
    }
    let alert = r.alert.clone().unwrap_or_else(|| r.id.clone());
    if !valid_rule_id(&alert) {
        return Err(e("alert must be 1-64 of [a-z0-9_-]"));
    }
    let dur = |d: &Option<RawDur>| d.as_ref().map(|d| d.ms()).transpose().map(|v| v.unwrap_or(0)).map_err(|m| e(&m));
    let group_by = |default: &[&str]| -> Result<Vec<String>, String> {
        let g = r.group_by.clone().unwrap_or_else(|| default.iter().map(|s| s.to_string()).collect());
        if let Some(bad) = g.iter().find(|f| !valid_group_field(f)) {
            return Err(e(&format!("group_by field {bad:?} (use node, service, source, subject, data.<key>)")));
        }
        Ok(g)
    };
    let patterns = |p: &Option<Vec<String>>, what: &str| -> Result<Vec<String>, String> {
        match p {
            Some(v) if !v.is_empty() && v.iter().all(|s| !s.is_empty()) => Ok(v.clone()),
            _ => Err(e(&format!("`{what}` must list event type patterns"))),
        }
    };
    let kind = match r.kind.as_str() {
        "threshold" => {
            let metric = r.metric.clone().ok_or_else(|| e("threshold needs `metric`"))?;
            let op = r.op.ok_or_else(|| e("threshold needs `op`"))?;
            let value = r.value.filter(|v| v.is_finite()).ok_or_else(|| e("threshold needs a finite `value`"))?;
            let agg = r.agg.unwrap_or(Agg::Last);
            let window_ms = dur(&r.window)?;
            if agg != Agg::Last && window_ms == 0 {
                return Err(e("avg/max/min need a `window`"));
            }
            let mut matchers: Vec<(String, String)> = r.labels.clone().into_iter().collect();
            matchers.sort();
            RuleKind::Threshold(Threshold {
                metric,
                matchers,
                divide_by: r.divide_by.clone(),
                agg,
                window_ms,
                op,
                value,
                for_ms: dur(&r.for_)?,
                resolve_agg: r.resolve_agg.unwrap_or(agg),
                resolve_value: r.resolve_value.filter(|v| v.is_finite()).unwrap_or(value),
                resolve_for_ms: dur(&r.resolve_for)?,
            })
        }
        "event_count" => {
            let g = group_by(&["node", "service"])?;
            if let Some(bad) = g.iter().find(|f| *f != "node" && *f != "service") {
                return Err(e(&format!("event_count can group by node and service only, not {bad:?}")));
            }
            let window_ms = dur(&r.window)?;
            if window_ms <= 0 {
                return Err(e("event_count needs a `window`"));
            }
            RuleKind::EventCount { types: patterns(&r.types, "types")?, count: r.count.filter(|c| *c > 0).ok_or_else(|| e("event_count needs `count` >= 1"))?, window_ms, group_by: g }
        }
        "event_state" => RuleKind::EventState {
            open: patterns(&r.open, "open")?,
            resolve: patterns(&r.resolve, "resolve")?,
            for_ms: dur(&r.for_)?,
            group_by: group_by(&["node", "service"])?,
        },
        "absence" => {
            let for_ms = dur(&r.for_)?;
            if for_ms <= 0 {
                return Err(e("absence needs `for`"));
            }
            let target = match r.target.as_deref().unwrap_or("frames") {
                "frames" => AbsenceTarget::Frames,
                "events" => AbsenceTarget::Events(patterns(&r.types, "types")?),
                other => return Err(e(&format!("absence target {other:?} (frames | events)"))),
            };
            let g = match target {
                AbsenceTarget::Frames => vec!["node".to_string()],
                AbsenceTarget::Events(_) => group_by(&["node", "source"])?,
            };
            RuleKind::Absence { target, for_ms, skip_offline: r.skip_offline.unwrap_or(true), group_by: g }
        }
        other => return Err(e(&format!("unknown kind {other:?} (threshold | event_count | event_state | absence)"))),
    };
    let summary = r.summary.clone().unwrap_or_else(|| r.id.clone());
    Ok(Rule { id: r.id, alert, severity: r.severity, summary: crate::model::event::sanitize_untrusted(&summary, 300), kind })
}

/// Parses a rules file body.
pub fn parse(text: &str) -> Result<Vec<Rule>, String> {
    let raw: RawFile = toml::from_str(text).map_err(|e| format!("rules file: {e}"))?;
    let mut rules = if raw.defaults { defaults() } else { Vec::new() };
    for r in raw.rules {
        let rule = convert(r)?;
        match rules.iter_mut().find(|x| x.id == rule.id) {
            Some(slot) if raw.defaults => *slot = rule,
            Some(_) => return Err(format!("rule {} is defined twice", rule.id)),
            None => rules.push(rule),
        }
    }
    for id in &raw.disable {
        if !rules.iter().any(|r| &r.id == id) {
            return Err(format!("disable: no rule {id:?}"));
        }
        rules.retain(|r| &r.id != id);
    }
    Ok(rules)
}

pub fn load(path: Option<&std::path::Path>) -> Result<Vec<Rule>, String> {
    match path {
        None => Ok(defaults()),
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("rules file {}: {e}", p.display()))?;
            parse(&text)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn th(id: &str, alert: &str, sev: Severity, summary: &str, metric: &str, matchers: &[(&str, &str)], divide_by: Option<&str>, agg: Agg, window_ms: i64, op: Op, value: f64, for_ms: i64, resolve_agg: Agg, resolve_value: f64) -> Rule {
    Rule {
        id: id.into(),
        alert: alert.into(),
        severity: sev,
        summary: summary.into(),
        kind: RuleKind::Threshold(Threshold {
            metric: metric.into(),
            matchers: matchers.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            divide_by: divide_by.map(Into::into),
            agg,
            window_ms,
            op,
            value,
            for_ms,
            resolve_agg,
            resolve_value,
            resolve_for_ms: for_ms,
        }),
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The default rules of architecture §9, one row per rule (a row with two conditions or two
/// severities is two rules sharing one alert).
pub fn defaults() -> Vec<Rule> {
    use Agg::*;
    use Op::*;
    use Severity::*;
    vec![
        th("cpu-high", "cpu-high", Warning, "CPU utilization above 90% (10 min average)", "node.cpu.utilization", &[], None, Avg, 10 * MINUTE, Gt, 0.9, 0, Avg, 0.8),
        th("linux-memory-available-low", "linux-memory-low", Warning, "Available memory below 10% of total for 5 min", "node.memory.available_bytes", &[], Some("node.memory.total_bytes"), Max, 5 * MINUTE, Lt, 0.1, 0, Min, 0.15),
        th("linux-memory-psi", "linux-memory-low", Warning, "Memory pressure stall (PSI some avg60) above 0.2 for 5 min", "node.memory.psi.some_avg60", &[], None, Min, 5 * MINUTE, Gt, 0.2, 0, Max, 0.1),
        // pressure state: 0 normal, 1 warning, 2 critical (collect/macos.rs)
        th("macos-memory-pressure-warning", "macos-memory-pressure", Warning, "macOS memory pressure at warning or worse for 5 min", "node.memory.pressure", &[], None, Min, 5 * MINUTE, Ge, 1.0, 0, Max, 1.0),
        th("macos-memory-pressure-critical", "macos-memory-pressure", Critical, "macOS memory pressure critical for 1 min", "node.memory.pressure", &[], None, Min, MINUTE, Ge, 2.0, 0, Max, 2.0),
        th("swap-thrash", "swap-thrash", Warning, "Swap-out above 10 MB/s (10 min average)", "node.swap.out_bytes_rate", &[], None, Avg, 10 * MINUTE, Gt, 10e6, 0, Avg, 5e6),
        th("disk-used-90", "disk-full", Warning, "Filesystem more than 90% used", "node.fs.used_bytes", &[], Some("node.fs.size_bytes"), Last, 0, Gt, 0.9, 2 * MINUTE, Last, 0.88),
        // Absolute free-space floor only where disks are large (mini; ams-watch parity). Small
        // partitions (openwrt's 1 GB root, /boot) are covered by the percentage rules above/below.
        th("disk-avail-low", "disk-full", Warning, "Filesystem has less than 5 GiB free", "node.fs.avail_bytes", &[("node", "mini")], None, Last, 0, Lt, 5.0 * GIB, 2 * MINUTE, Last, 6.0 * GIB),
        th("disk-used-95", "disk-full", Critical, "Filesystem more than 95% used", "node.fs.used_bytes", &[], Some("node.fs.size_bytes"), Last, 0, Gt, 0.95, 2 * MINUTE, Last, 0.93),
        Rule {
            id: "node-offline".into(),
            alert: "node-offline".into(),
            severity: Critical,
            summary: "Node offline for 2 min".into(),
            kind: RuleKind::EventState { open: strs(&["node.offline"]), resolve: strs(&["node.online"]), for_ms: 2 * MINUTE, group_by: strs(&["node"]) },
        },
        Rule {
            id: "crash-loop".into(),
            alert: "crash-loop".into(),
            severity: Error,
            summary: "Service crashed 3 or more times in 10 min".into(),
            kind: RuleKind::EventCount { types: strs(&["service.crashed"]), count: 3, window_ms: 10 * MINUTE, group_by: strs(&["node", "service"]) },
        },
        Rule {
            id: "health-failed".into(),
            alert: "health-failed".into(),
            severity: Error,
            summary: "Health check failing".into(),
            // `data.source` is the check (`health:<service>:<index>`, or the node source's id): a service
            // or a node can have several, and each fails and recovers on its own.
            kind: RuleKind::EventState { open: strs(&["health.failed"]), resolve: strs(&["health.recovered"]), for_ms: 0, group_by: strs(&["node", "service", "data.source"]) },
        },
        Rule {
            id: "job-failed".into(),
            alert: "job-failed".into(),
            severity: Error,
            summary: "Scheduled job failed or has not succeeded in time".into(),
            kind: RuleKind::EventState { open: strs(&["job.failed", "job.overdue"]), resolve: strs(&["job.succeeded", "job.disabled"]), for_ms: 0, group_by: strs(&["node", "service"]) },
        },
        th("app-log-errors", "app-error-rate", Warning, "Service log error lines above 1/s (5 min average)", "log.lines", &[("level", "error")], None, Avg, 5 * MINUTE, Gt, 1.0, 0, Avg, 0.5),
        th("caddy-5xx", "app-error-rate", Warning, "Caddy 5xx responses above 0.5/s (5 min average)", "caddy.requests", &[("class", "5xx")], None, Avg, 5 * MINUTE, Gt, 0.5, 0, Avg, 0.2),
        th("cert-expiry", "cert-expiry", Warning, "TLS certificate expires in less than 14 days", "cert.days_left", &[], None, Last, 0, Lt, 14.0, 0, Last, 15.0),
        th("cert-expiry-critical", "cert-expiry", Critical, "TLS certificate expires in less than 3 days", "cert.days_left", &[], None, Last, 0, Lt, 3.0, 0, Last, 4.0),
        Rule {
            id: "source-unavailable".into(),
            alert: "source-unavailable".into(),
            severity: Warning,
            summary: "Information source failing for 5 min".into(),
            // Not the event's own `source`: that path ends in the kind, which all http (log, cert, ...)
            // sources of a node share.
            kind: RuleKind::EventState { open: strs(&["source.unavailable"]), resolve: strs(&["source.recovered"]), for_ms: 5 * MINUTE, group_by: strs(&["node", "data.source"]) },
        },
        Rule {
            id: "data-stale".into(),
            alert: "data-stale".into(),
            severity: Warning,
            summary: "No metric frames from an online node for 90 s (collection stuck)".into(),
            kind: RuleKind::Absence { target: AbsenceTarget::Frames, for_ms: 90 * SECOND, skip_offline: true, group_by: strs(&["node"]) },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("service.*", "service.crashed"));
        assert!(!glob("service.*", "services"));
        assert!(glob("*", "x"));
        assert!(glob("a*c*e", "abcde"));
        assert!(!glob("a*c*e", "abcd"));
        assert!(glob("health.failed", "health.failed"));
        assert_eq!(sql_glob("a?[b*"), "a[?][[]b*");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), 90_000);
        assert_eq!(parse_duration("10m").unwrap(), 600_000);
        assert_eq!(parse_duration("12h").unwrap(), 12 * HOUR);
        assert_eq!(parse_duration("500ms").unwrap(), 500);
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn defaults_cover_architecture_table() {
        let d = defaults();
        let alerts: std::collections::BTreeSet<&str> = d.iter().map(|r| r.alert.as_str()).collect();
        for a in ["cpu-high", "linux-memory-low", "macos-memory-pressure", "swap-thrash", "disk-full", "node-offline", "crash-loop", "health-failed", "job-failed", "app-error-rate", "cert-expiry", "source-unavailable", "data-stale"] {
            assert!(alerts.contains(a), "missing default alert {a}");
        }
        assert_eq!(alerts.len(), 13, "one alert per row of architecture §9");
        let ids: std::collections::HashSet<&str> = d.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids.len(), d.len(), "rule ids unique");
    }

    #[test]
    fn file_merge_override_disable() {
        let text = r#"
defaults = true
disable = ["swap-thrash"]

[[rule]]
id = "cpu-high"
kind = "threshold"
severity = "error"
metric = "node.cpu.utilization"
agg = "avg"
window = "5m"
op = ">"
value = 0.95

[[rule]]
id = "disk-avail-15g"
alert = "disk-full"
kind = "threshold"
severity = "warning"
metric = "node.fs.avail_bytes"
labels = { mount = "/Volumes/MiniSSD" }
op = "<"
value = 16106127360
for = 120
"#;
        let rules = parse(text).unwrap();
        assert!(!rules.iter().any(|r| r.id == "swap-thrash"));
        let cpu = rules.iter().find(|r| r.id == "cpu-high").unwrap();
        assert_eq!(cpu.severity, Severity::Error);
        let RuleKind::Threshold(t) = &cpu.kind else { panic!() };
        assert_eq!(t.window_ms, 5 * MINUTE);
        assert_eq!(t.resolve_value, 0.95);
        let d = rules.iter().find(|r| r.id == "disk-avail-15g").unwrap();
        assert_eq!(d.alert, "disk-full");
        let RuleKind::Threshold(t) = &d.kind else { panic!() };
        assert_eq!(t.for_ms, 120_000);
        assert_eq!(t.matchers, vec![("mount".to_string(), "/Volumes/MiniSSD".to_string())]);
    }

    #[test]
    fn file_errors() {
        assert!(parse("[[rule]]\nid = \"x\"\nkind = \"threshold\"\nseverity = \"warning\"\n").is_err());
        assert!(parse("[[rule]]\nid = \"x\"\nkind = \"nope\"\nseverity = \"warning\"\n").is_err());
        assert!(parse("[[rule]]\nid = \"x\"\nkind = \"event_count\"\nseverity = \"warning\"\ntypes=[\"a.b\"]\ncount=2\nwindow=\"1m\"\ntypo=1\n").is_err());
        assert!(parse("disable = [\"nope\"]\n").is_err());
        let ok = parse("[[rule]]\nid = \"x\"\nkind = \"event_count\"\nseverity = \"warning\"\ntypes=[\"a.b\"]\ncount=2\nwindow=\"1m\"\n").unwrap();
        assert_eq!(ok.len(), 1);
    }
}
