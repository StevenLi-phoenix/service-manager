//! Agent sources (architecture §8): health checks, LogGate log source, cert, tailscale, systemd,
//! command, launchd observer. Owner: agent-sources. agent-core only uses the items below.
//!
//! Contract with agent-core:
//! - agent-core owns the tokio runtime (current_thread), the event queue and the push loop.
//! - Sources emit through `Emit` (an unbounded channel of finished `Event`s; agent-core fills
//!   `seq`/`node` if missing). Each source runs as its own task; a slow or failing source must not
//!   delay others. Release builds use `panic = "abort"`: never panic on external input.
//! - Service log files are `~/srv/logs/<id>/{stdout,stderr}.log` on macOS (agent-core rotates them
//!   with copytruncate, so a tailer must handle truncation). Docker logs come from the Docker API.
#![allow(dead_code)]

pub mod gate;
pub mod text;

use crate::model::event::Event;
use crate::model::proto::SourceStatus;
use crate::model::spec::{NodeSpec, ServiceSpec};

pub type Emit = tokio::sync::mpsc::UnboundedSender<Event>;

/// Where a service's logs come from, decided by agent-core's runtime adapter.
#[derive(Debug, Clone)]
pub enum LogInput {
    Files(Vec<std::path::PathBuf>),
    Docker { container: String },
    None,
}

/// All running sources of this node. Dropping it stops them.
pub struct Sources {}

impl Sources {
    pub fn new(_node: &str, _emit: Emit) -> Sources {
        Sources {}
    }
    /// (Re)configure node-level sources from the node declaration.
    pub fn apply_node(&mut self, _spec: &NodeSpec) {}
    /// (Re)configure a service's health checks and log source. Called on apply and on agent start.
    pub fn apply_service(&mut self, _spec: &ServiceSpec, _logs: LogInput) {}
    pub fn remove_service(&mut self, _id: &str) {}
    /// agent-core reports runtime transitions so health checks restart their start grace on (re)start.
    pub fn service_started(&mut self, _id: &str) {}
    /// Current health per service: healthy | unhealthy | starting | unknown | none.
    pub fn health(&self, _id: &str) -> String {
        "none".into()
    }
    pub fn statuses(&self) -> Vec<SourceStatus> {
        Vec::new()
    }
}
