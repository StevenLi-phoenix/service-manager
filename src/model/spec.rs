//! Declarations (TOML on disk, JSON on the wire). `service-manager apply -f <dir>` sends them to
//! the hub, which keeps revisions and delivers them to the owning node's controller.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One service. File: `services/<id>.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    pub id: String,
    /// Node name that runs it (explicit placement; no scheduling).
    pub node: String,
    #[serde(default)]
    pub description: String,
    pub runtime: RuntimeKind,
    #[serde(default)]
    pub desired: Desired,
    pub exec: Exec,
    #[serde(default)]
    pub launchd: LaunchdOpts,
    /// runtime = "docker": what container to run (architecture §5.3).
    #[serde(default, skip_serializing_if = "DockerOpts::is_empty")]
    pub docker: DockerOpts,
    #[serde(default)]
    pub health: Vec<HealthCheck>,
    #[serde(default)]
    pub logs: LogOpts,
    #[serde(default)]
    pub stop: StopOpts,
    /// TCC services the service needs on macOS (e.g. ["fda"]); the controller checks and reports.
    #[serde(default)]
    pub tcc: Vec<String>,
    /// Ids of services this one needs (informational; launchd has no ordering).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Tokens with `operate:<id>` may start/stop/restart it; `deploy:<id>` may change it.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    Launchd,
    Docker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Desired {
    #[default]
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    pub argv: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    /// Complete environment (nothing inherited). HOME/PATH/LANG must be set here if needed.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Secret names; values live in the node's secret store and are never in the spec.
    #[serde(default)]
    pub secrets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LaunchdOpts {
    /// always → KeepAlive=true; on-failure → {SuccessfulExit=false, Crashed=true}; never → false
    pub restart: Restart,
    pub throttle_s: u32,
    /// ExitTimeOut and launch.json stop_timeout_s.
    pub stop_timeout_s: u32,
    pub process_type: String,
}

impl Default for LaunchdOpts {
    fn default() -> Self {
        LaunchdOpts { restart: Restart::Always, throttle_s: 10, stop_timeout_s: 20, process_type: "Standard".into() }
    }
}

/// Container parameters for `runtime = "docker"`. `exec.argv` becomes the container command
/// (empty = the image's default), `exec.env` + `exec.secrets` its environment, `exec.workdir`
/// its working directory, `launchd.stop_timeout_s` the stop timeout and `logs.max_bytes` /
/// `logs.keep` the `local` log driver limits. The controller enforces the node's policy (§5.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct DockerOpts {
    /// Image pinned by digest (`repo@sha256:…`). Required unless `container` is set.
    pub image: Option<String>,
    /// Manage an existing container by name instead of creating `service-manager-<id>`:
    /// start/stop/restart/logs/observe only; it is never recreated or removed.
    pub container: Option<String>,
    /// `HOST_IP:HOST_PORT:CONTAINER_PORT[/tcp|udp]`; HOST_IP must be 127.0.0.1 or a tailnet IP.
    pub ports: Vec<String>,
    /// `volume-name:/path[:ro]` or `/host/path:/path[:ro]` (host path under the node's allowed roots).
    pub volumes: Vec<String>,
    /// A user-defined network name (default bridge). `host` and `container:*` are refused.
    pub network: Option<String>,
    /// Capabilities to add back after `CapDrop = ALL` (node allowlist).
    pub cap_add: Vec<String>,
    /// Device paths (node allowlist), e.g. `/dev/dri`.
    pub devices: Vec<String>,
    pub user: Option<String>,
    /// Docker restart policy; default follows `launchd.restart` (always → unless-stopped).
    pub restart: Option<Restart>,
}

impl DockerOpts {
    pub fn is_empty(&self) -> bool {
        *self == DockerOpts::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    /// http | tcp | command
    pub kind: String,
    /// http: full URL; tcp: host:port
    #[serde(default)]
    pub target: Option<String>,
    /// command: argv
    #[serde(default)]
    pub argv: Vec<String>,
    /// http: accepted status range, e.g. "200-399"
    #[serde(default = "default_expect")]
    pub expect: String,
    #[serde(default = "d30")]
    pub interval_s: u32,
    #[serde(default = "d5")]
    pub timeout_s: u32,
    #[serde(default = "d3")]
    pub failure_threshold: u32,
    #[serde(default = "d1")]
    pub recovery_threshold: u32,
    #[serde(default)]
    pub start_grace_s: u32,
}

fn default_expect() -> String {
    "200-399".into()
}
fn d30() -> u32 {
    30
}
fn d5() -> u32 {
    5
}
fn d3() -> u32 {
    3
}
fn d1() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogOpts {
    /// Tail stdout/stderr through LogGate and emit `log.error`.
    pub gate: bool,
    /// AMS log formats: "plain" | "json" | "level-prefix". A level the line states itself
    /// (`<timestamp> LEVEL ...`, JSON `level`/`severity`) wins in all of them; "level-prefix"
    /// also trusts a bare `LEVEL logger:` prefix. Lines without a level go by keywords.
    pub format: String,
    /// Rotate when a file exceeds this size; keep `keep` rotated copies.
    pub max_bytes: u64,
    pub keep: u32,
}

impl Default for LogOpts {
    fn default() -> Self {
        LogOpts { gate: true, format: "plain".into(), max_bytes: 64 << 20, keep: 2 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct StopOpts {
    /// Precondition for stop/restart (drain check): argv that must exit 0, else the operation is rejected.
    pub pre: Vec<String>,
}

/// Node-level sources (file: `nodes/<node>.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSpec {
    pub node: String,
    #[serde(default)]
    pub sources: Vec<SourceSpec>,
}

/// One source. `kind`: http | tcp | command | cert | tailscale | systemd | launchd | log.
/// Kind-specific settings go in `config` (validated by the source implementation).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    pub id: String,
    pub kind: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "d60")]
    pub interval_s: u32,
    #[serde(default)]
    pub config: serde_json::Value,
}

fn yes() -> bool {
    true
}
fn d60() -> u32 {
    60
}

impl ServiceSpec {
    pub fn validate(&self) -> Result<(), String> {
        if !crate::util::valid_id(&self.id) {
            return Err(format!("id {:?}: must match ^[a-z][a-z0-9-]{{0,31}}$", self.id));
        }
        match self.runtime {
            RuntimeKind::Launchd if self.exec.argv.is_empty() => return Err(format!("{}: exec.argv is empty", self.id)),
            RuntimeKind::Docker if self.docker.image.is_none() && self.docker.container.is_none() => {
                return Err(format!("{}: docker.image or docker.container is required", self.id));
            }
            _ => {}
        }
        for s in &self.exec.secrets {
            if !crate::launch::valid_secret_name(s) {
                return Err(format!("{}: invalid secret name {s:?}", self.id));
            }
        }
        for h in &self.health {
            match h.kind.as_str() {
                "http" | "tcp" if h.target.is_some() => {}
                "command" if !h.argv.is_empty() => {}
                k => return Err(format!("{}: health kind {k:?} missing target/argv or unknown", self.id)),
            }
        }
        Ok(())
    }
}
