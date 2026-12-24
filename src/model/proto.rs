//! Controller ↔ hub protocol (HTTP/1.1 + JSON over the tailnet; controller always connects out).
//! Endpoints (architecture §4):
//!   POST /v1/controller/hello                      Hello → HelloResp
//!   POST /v1/controller/push                       Push → PushResp   (hub persists, then acks the batch)
//!   GET  /v1/controller/commands?after=<id>&wait=25 → Vec<Command>   (long poll)
//!   POST /v1/controller/results                    CommandResult → {}
//! Auth: `Authorization: Bearer <token>`; controller tokens carry scope `node:<name>`.

use serde::{Deserialize, Serialize};

use super::event::Event;
use super::spec::{NodeSpec, ServiceSpec};
use crate::collect::{Capability, Series};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    pub os_version: String,
    pub arch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub node: String,
    pub controller_version: String,
    pub platform: Platform,
    pub capabilities: Vec<Capability>,
    pub boot_time: u64,
    pub clock_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResp {
    pub accepted: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub hub_time_ms: i64,
    /// Latest revision of declarations for this node; controller compares with its cache.
    pub spec_revision: i64,
}

/// A frame on the wire. `columns` is sent when the hub asked for this schema
/// (PushResp.need_schema) or on the first frame after hello.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireFrame {
    pub ts_ms: i64,
    pub schema_hash: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<Series>>,
    /// NaN is sent as null.
    pub values: Vec<Option<f32>>,
}

/// Current state of one managed or observed service, as the controller sees it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServiceStatus {
    pub id: String,
    pub managed: bool,
    pub desired: String,
    /// running | exited | scheduled | not-loaded | crash-looping | unknown
    pub runtime_state: String,
    /// healthy | unhealthy | starting | unknown | none
    pub health: String,
    pub pid: Option<i64>,
    pub restarts: Option<i64>,
    pub last_exit: Option<String>,
    pub started_at_ms: Option<i64>,
    pub spec_revision: Option<i64>,
    /// Scheduled jobs: start of the last finished run, end of the last successful one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SourceStatus {
    pub id: String,
    pub kind: String,
    /// ok | failing | disabled
    pub state: String,
    pub last_ok_ms: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub services: Vec<ServiceStatus>,
    pub sources: Vec<SourceStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Push {
    pub node: String,
    /// Monotonic per controller (survives restarts via the spool).
    pub batch: u64,
    pub frames: Vec<WireFrame>,
    pub events: Vec<Event>,
    #[serde(default)]
    pub snapshot: Option<Snapshot>,
    /// Set when the batch is replayed from the spool (hub does not evaluate thresholds on it).
    #[serde(default)]
    pub replay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushResp {
    pub acked_batch: u64,
    /// Schema hashes the hub does not know; resend frames with `columns`.
    #[serde(default)]
    pub need_schema: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandBody {
    ApplyService { spec: ServiceSpec, revision: i64 },
    RemoveService { id: String },
    ApplyNode { spec: NodeSpec, revision: i64 },
    Start { id: String },
    Stop { id: String },
    Restart { id: String },
    Logs { id: String, tail: u32, since_ms: Option<i64>, grep: Option<String>, max_bytes: u32 },
    Processes { sort: String, limit: u32 },
    /// Value is base64; written to the node's secret store (0600) and never echoed back.
    SecretSet { id: String, name: String, value_b64: String },
    SecretCheck { id: String },
    RotateLogs { id: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    pub id: i64,
    pub expires_at_ms: i64,
    /// Operation id for audit/correlation (the Idempotency-Key of the API request).
    #[serde(default)]
    pub operation: Option<String>,
    pub body: CommandBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub id: i64,
    /// ok | error | rejected | expired
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub output: serde_json::Value,
}
