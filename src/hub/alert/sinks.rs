//! Sinks: dsh (primary), notify (fallback), log. Each keeps a durable cursor over `events.seq`.
//! Owner: hub-alerts.
#![allow(dead_code)]

pub struct SinkConfig {
    pub db_path: std::path::PathBuf,
    /// `log` only during the read-only rehearsal; `dsh,notify,log` in production.
    pub enabled: Vec<String>,
    pub state_dir: std::path::PathBuf,
}

/// Runs forever on the hub's runtime; opens its own connection to hub.db.
pub async fn run(_cfg: SinkConfig) {}
