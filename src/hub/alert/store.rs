//! hub.db tables owned by hub-alerts, and silences (shared by the engine and the sinks).

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use super::rules::{glob, parse_duration};
use crate::model::event::{Event, parse_rfc3339_ms, sanitize_untrusted, ulid};
use crate::util::rfc3339;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS alert_conditions (
  key TEXT PRIMARY KEY, rule_id TEXT NOT NULL, labels TEXT NOT NULL, state TEXT NOT NULL,
  since INTEGER NOT NULL, resolve_since INTEGER, value REAL, trigger TEXT, delayed INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS alerts (
  fingerprint TEXT PRIMARY KEY, rule_id TEXT NOT NULL, labels TEXT NOT NULL, state TEXT NOT NULL,
  severity INTEGER NOT NULL, summary TEXT NOT NULL, started_at INTEGER NOT NULL, resolved_at INTEGER,
  last_notified_at INTEGER, notified_severity INTEGER, due_since INTEGER, acked_by TEXT, acked_at INTEGER,
  value REAL, trigger TEXT, delayed INTEGER NOT NULL DEFAULT 0, members TEXT NOT NULL DEFAULT '[]');
CREATE INDEX IF NOT EXISTS alerts_state ON alerts(state);
CREATE TABLE IF NOT EXISTS alert_history (
  id INTEGER PRIMARY KEY, fingerprint TEXT NOT NULL, time_ms INTEGER NOT NULL, action TEXT NOT NULL,
  severity INTEGER, data TEXT);
CREATE INDEX IF NOT EXISTS alert_history_fp ON alert_history(fingerprint, time_ms);
CREATE INDEX IF NOT EXISTS alert_history_time ON alert_history(time_ms);
CREATE TABLE IF NOT EXISTS silences (
  id TEXT PRIMARY KEY, matchers TEXT NOT NULL, starts_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
  reason TEXT NOT NULL, created_by TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS alert_seen (rule_id TEXT NOT NULL, key TEXT NOT NULL, labels TEXT NOT NULL, PRIMARY KEY (rule_id, key));
CREATE TABLE IF NOT EXISTS alert_offline_nodes (node TEXT PRIMARY KEY, since INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sink_cursors (sink TEXT PRIMARY KEY, seq INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sink_status (
  sink TEXT PRIMARY KEY, failing_since INTEGER, last_ok_ms INTEGER, last_error TEXT, failures INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS sink_sent (sink TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY (sink, seq));
";

pub fn create(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    // v2: conditions remember the rule selector they were opened under (see `rules::selector`).
    let has_selector: bool = db.query_row("SELECT COUNT(*) FROM pragma_table_info('alert_conditions') WHERE name = 'selector'", [], |r| r.get::<_, i64>(0))? > 0;
    if !has_selector {
        db.execute_batch("ALTER TABLE alert_conditions ADD COLUMN selector TEXT")?;
    }
    Ok(())
}

/// Alert history entries are kept one year (architecture §7.2).
pub const HISTORY_KEEP_MS: i64 = 365 * 24 * 3600 * 1000;

pub fn history(db: &Connection, fp: &str, now: i64, action: &str, severity: Option<i64>, data: &Value) {
    if let Err(e) = db.execute(
        "INSERT INTO alert_history (fingerprint, time_ms, action, severity, data) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![fp, now, action, severity, data.to_string()],
    ) {
        crate::log!(crate::util::ERROR, "alert", "history write failed for {fp}: {e}");
    }
}

#[derive(Debug, Clone)]
pub struct Silence {
    pub id: String,
    pub matchers: Vec<(String, String)>,
    pub starts_at: i64,
    pub expires_at: i64,
    pub reason: String,
    pub created_by: Option<String>,
    pub created_at: i64,
}

impl Silence {
    pub fn active(&self, now: i64) -> bool {
        self.starts_at <= now && now < self.expires_at
    }
    pub fn json(&self, now: i64) -> Value {
        let m: Map<String, Value> = self.matchers.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        json!({
            "id": self.id, "matchers": m, "starts_at": rfc3339(self.starts_at), "expires_at": rfc3339(self.expires_at),
            "reason": self.reason, "created_by": self.created_by, "created_at": rfc3339(self.created_at),
            "active": self.active(now),
        })
    }
    /// For an alert: every matcher must match. `rule` matches the alert name or a member rule id;
    /// other keys match the alert's labels (`node`, `service`, `mount`, ...) or `fingerprint`.
    pub fn matches_alert(&self, fp: &str, alert: &str, rule_ids: &[String], labels: &[(String, String)]) -> bool {
        self.matchers.iter().all(|(k, v)| match k.as_str() {
            "fingerprint" => glob(v, fp),
            "rule" | "alert" => glob(v, alert) || rule_ids.iter().any(|r| glob(v, r)),
            "type" => false,
            _ => labels.iter().any(|(lk, lv)| lk == k && glob(v, lv)),
        })
    }
    /// For an arbitrary label set (e.g. an operation on node/service): every matcher's key must be
    /// among the labels and match; `rule`/`fingerprint`/`type` silences only apply if given as labels.
    pub fn matches_labels(&self, labels: &[(&str, &str)]) -> bool {
        self.matchers.iter().all(|(k, v)| labels.iter().any(|(lk, lv)| lk == k && glob(v, lv)))
    }
    /// For a plain event passed through by a sink: only `node`, `service` and `type` matchers apply;
    /// a silence with any other matcher does not silence raw events.
    pub fn matches_event(&self, ev: &Event) -> bool {
        self.matchers.iter().all(|(k, v)| match k.as_str() {
            "node" => ev.node.as_deref().is_some_and(|n| glob(v, n)),
            "service" => ev.service.as_deref().is_some_and(|s| glob(v, s)),
            "type" => glob(v, &ev.ty),
            _ => false,
        })
    }
}

pub fn silences(db: &Connection) -> Vec<Silence> {
    let mut out = Vec::new();
    let Ok(mut st) = db.prepare_cached("SELECT id, matchers, starts_at, expires_at, reason, created_by, created_at FROM silences ORDER BY created_at") else {
        return out;
    };
    let rows = st.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, i64>(6)?))
    });
    if let Ok(rows) = rows {
        for (id, m, starts_at, expires_at, reason, created_by, created_at) in rows.flatten() {
            let matchers = serde_json::from_str::<Map<String, Value>>(&m)
                .map(|m| m.into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string()))).collect())
                .unwrap_or_default();
            out.push(Silence { id, matchers, starts_at, expires_at, reason, created_by, created_at });
        }
    }
    out
}

pub fn active_silences(db: &Connection, now: i64) -> Vec<Silence> {
    silences(db).into_iter().filter(|s| s.active(now)).collect()
}

const MAX_SILENCE_MS: i64 = 90 * 24 * 3600 * 1000;

fn time_field(v: &Value) -> Result<i64, String> {
    match v {
        Value::Number(n) => n.as_i64().ok_or_else(|| "time must be epoch ms".to_string()),
        Value::String(s) => parse_rfc3339_ms(s).ok_or_else(|| format!("time {s:?} is not RFC 3339 UTC (…Z)")),
        _ => Err("time must be RFC 3339 or epoch ms".into()),
    }
}

/// Parses and stores a silence from a `POST /v1/silences` body:
/// `{"matchers": {"node": "mini", "service": "kaorou-*", "rule": "...", "type": "log.*"},
///   "duration": "30m" | "expires_at": "<rfc3339>|ms", "starts_at"?: ..., "reason": "...", "created_by"?: "..."}`.
/// `node`, `service`, `rule`, `fingerprint`, `type` may also be given at the top level.
pub fn silence_add(db: &Connection, body: &Value, now: i64) -> Result<Silence, String> {
    let obj = body.as_object().ok_or("body must be a JSON object")?;
    let mut matchers: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str, v: &Value| -> Result<(), String> {
        let s = v.as_str().ok_or_else(|| format!("matcher {k} must be a string"))?;
        if s.is_empty() || s.len() > 200 || s.chars().any(|c| c.is_control()) {
            return Err(format!("matcher {k} must be 1-200 printable characters"));
        }
        if k.is_empty() || k.len() > 64 || !k.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'.') {
            return Err(format!("matcher name {k:?} must be [a-z0-9_.]"));
        }
        if !matchers.iter().any(|(mk, _)| mk == k) {
            matchers.push((k.to_string(), s.to_string()));
        }
        Ok(())
    };
    if let Some(m) = obj.get("matchers") {
        let m = m.as_object().ok_or("matchers must be an object")?;
        for (k, v) in m {
            add(k, v)?;
        }
    }
    for k in ["node", "service", "rule", "fingerprint", "type"] {
        if let Some(v) = obj.get(k) {
            add(k, v)?;
        }
    }
    if matchers.is_empty() {
        return Err("a silence needs at least one matcher (node, service, rule, fingerprint, type or a label)".into());
    }
    matchers.sort();
    let reason = obj.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if reason.is_empty() {
        return Err("reason is required".into());
    }
    let starts_at = obj.get("starts_at").map(time_field).transpose()?.unwrap_or(now);
    let expires_at = match (obj.get("expires_at"), obj.get("duration"), obj.get("duration_s")) {
        (Some(t), _, _) => time_field(t)?,
        (None, Some(Value::String(d)), _) => starts_at + parse_duration(d)?,
        (None, _, Some(Value::Number(n))) => starts_at + n.as_i64().ok_or("duration_s must be an integer")? * 1000,
        _ => return Err("give duration (e.g. \"30m\") or expires_at".into()),
    };
    if expires_at <= now || expires_at <= starts_at {
        return Err("silence would already be expired".into());
    }
    if expires_at - starts_at > MAX_SILENCE_MS {
        return Err("silences last at most 90 days".into());
    }
    let created_by = obj.get("created_by").or_else(|| obj.get("by")).and_then(Value::as_str).map(|s| sanitize_untrusted(s, 100));
    let s = Silence { id: ulid(now), matchers, starts_at, expires_at, reason: sanitize_untrusted(reason, 500), created_by, created_at: now };
    let m: Map<String, Value> = s.matchers.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
    db.execute(
        "INSERT INTO silences (id, matchers, starts_at, expires_at, reason, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![s.id, Value::Object(m).to_string(), s.starts_at, s.expires_at, s.reason, s.created_by, s.created_at],
    )
    .map_err(|e| format!("store silence: {e}"))?;
    Ok(s)
}

/// Durable sink cursor: the last `events.seq` the sink has finished with.
pub fn cursor_get(db: &Connection, sink: &str) -> rusqlite::Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    db.query_row("SELECT seq FROM sink_cursors WHERE sink = ?1", [sink], |r| r.get(0)).optional()
}

pub fn cursor_set(db: &Connection, sink: &str, seq: i64) -> rusqlite::Result<()> {
    db.execute("INSERT INTO sink_cursors (sink, seq) VALUES (?1, ?2) ON CONFLICT(sink) DO UPDATE SET seq = excluded.seq", params![sink, seq])?;
    Ok(())
}
