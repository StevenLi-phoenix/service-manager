//! `service-manager hub`: HTTP API, event store, frame store, alerting and sinks.
//! Owner: hub-core (everything here except `alert/`) and hub-alerts (`alert/`).
//!
//! Contract between hub-core and hub-alerts (see `alert/mod.rs`):
//! - hub-core owns `<data>/hub.db` and its tables `events`, `specs`, `tokens`, `commands`,
//!   `idempotency`, `nodes`; frames live in `FrameStore` (`<data>/frames.db`).
//! - `events` schema (fixed, hub-alerts reads it):
//!   `events(seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, time_ms INTEGER NOT NULL,
//!   type TEXT NOT NULL, node TEXT, service TEXT, severity INTEGER NOT NULL, json TEXT NOT NULL)`
//!   where `json` is the full CloudEvent with `seq` filled in.
//! - hub-core calls `AlertEngine::on_event` for every newly stored event (not for replays' threshold
//!   evaluation), `on_frame` for every live frame, and `tick` every 5 s; the events they return are
//!   stored like any other event (and fed back to `on_event`).
//! - Sinks run as their own task (`alert::sinks::run`) with their own SQLite connection to hub.db.

pub mod alert;

pub fn main(_p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    Err("hub: not implemented yet".into())
}
