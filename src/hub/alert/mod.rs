//! Alert rules, alert state, silences/acks and sinks (architecture §9, §10.2).
//! Owner: hub-alerts. hub-core only uses the items below; keep their signatures.
#![allow(dead_code)]

use crate::collect::Series;
use crate::model::event::Event;

pub mod sinks;

/// Alert engine. Its tables (`alerts`, `alert_history`, `silences`, `sink_cursors`, ...) live in
/// hub.db and are created by `open`.
pub struct AlertEngine {}

pub struct AlertConfig {
    /// Rules file (TOML); `None` = built-in defaults from architecture §9.
    pub rules_path: Option<std::path::PathBuf>,
}

impl AlertEngine {
    pub fn open(_db: &rusqlite::Connection, _cfg: &AlertConfig) -> rusqlite::Result<AlertEngine> {
        Ok(AlertEngine {})
    }
    /// A stored event (has `seq`). Returns derived events (`alert.firing`, `alert.resolved`, ...).
    pub fn on_event(&mut self, _db: &rusqlite::Connection, _ev: &Event) -> Vec<Event> {
        Vec::new()
    }
    /// A live (non-replayed) frame from `node`. `values[i]` belongs to `columns[i]`; NaN = missing.
    pub fn on_frame(&mut self, _db: &rusqlite::Connection, _node: &str, _ts_ms: i64, _columns: &[Series], _values: &[f32]) -> Vec<Event> {
        Vec::new()
    }
    /// Called every 5 s: `for` durations, absence rules, repeat intervals, group_wait flushes.
    pub fn tick(&mut self, _db: &rusqlite::Connection, _now_ms: i64) -> Vec<Event> {
        Vec::new()
    }
    /// For `GET /v1/alerts` (JSON array of current alerts, firing first).
    pub fn list(&self, _db: &rusqlite::Connection) -> serde_json::Value {
        serde_json::json!([])
    }
    /// `POST /v1/silences` body; returns the stored silence (with id).
    pub fn silence_add(&mut self, _db: &rusqlite::Connection, _body: &serde_json::Value) -> Result<serde_json::Value, String> {
        Err("not implemented".into())
    }
    pub fn silence_list(&self, _db: &rusqlite::Connection) -> serde_json::Value {
        serde_json::json!([])
    }
    pub fn silence_delete(&mut self, _db: &rusqlite::Connection, _id: &str) -> Result<(), String> {
        Err("not implemented".into())
    }
    /// `POST /v1/alerts/<fingerprint>/ack`.
    pub fn ack(&mut self, _db: &rusqlite::Connection, _fingerprint: &str, _by: &str) -> Result<serde_json::Value, String> {
        Err("not implemented".into())
    }
}
