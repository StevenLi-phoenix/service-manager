//! Controller sources (architecture §8): health checks, LogGate log source, cert, tailscale, systemd,
//! command, launchd observer. Owner: controller-sources. controller-core only uses the items below.
//!
//! Contract with controller-core:
//! - controller-core owns the tokio runtime (current_thread), the event queue and the push loop.
//! - Sources emit through `Emit` (an unbounded channel of finished `Event`s; controller-core fills
//!   `seq`/`node` if missing). Each source runs as its own task; a slow or failing source must not
//!   delay others. Release builds use `panic = "abort"`: never panic on external input.
//! - Service log files are `~/srv/logs/<id>/{stdout,stderr}.log` on macOS (controller-core rotates them
//!   with copytruncate, so a tailer must handle truncation). Docker logs come from the Docker API.
//!
//! Layout and what each piece ports from AMS (ec9baac) / ams-watch:
//!
//! | module        | does                                                   | ports                                  |
//! |---------------|--------------------------------------------------------|----------------------------------------|
//! | `text`        | line severity, cause signature, redaction              | `ams.events`, `ams.ops.text`, `ams.platform.policy` normalisation, `ams.ops.observe.logs.classify` |
//! | `gate`        | LogGate NEW/BACK/FLAP, JobGate, HealthGate             | `ams.ops.gate` + `GateConfig` thresholds |
//! | `tail`        | file tailing across truncation/rotation                | `ams.ops.observe.logs.read_new`        |
//! | `logsrc`      | `log` source: files or Docker → classify → gate → `log.error`/`log.warning` | `ams.ops.engine._log_incidents` |
//! | `health`      | http/tcp/command checks, starting→healthy⇄unhealthy    | AMS supervisor probe, `HealthGate`     |
//! | `queue`       | `command` source in queue mode, `queue.job_stuck`      | ams-watch `watch.py` `jobs` + `stamp`  |
//! | `launchd`     | observer for unmanaged launchd jobs                    | `ams.ops.observe.launchd`, `JobGate`   |
//! | `tailscale`   | peers, backend, `node.tailscale_service_missing`       | `ams.ops.actions.missing_services`     |
//! | `cert`, `systemd`, `metrics` (caddy, prometheus) | new in service-manager           | —                                      |
//! | `core`, `exec`| status/backoff/isolation, subprocess + HTTP helpers    | —                                      |
//!
//! Every source is its own tokio task; every run has a timeout; blocking file I/O runs on the
//! blocking pool; a failing run marks only that source `failing` (`source.unavailable`, then
//! `source.recovered`) and backs off (§8.1, §13).
// Until controller-core wires `Sources` in, most of this tree is unreachable from `main`.
#![allow(dead_code)]

pub mod cert;
pub mod core;
pub mod exec;
pub mod gate;
pub mod health;
pub mod launchd;
pub mod logsrc;
pub mod metrics;
pub mod queue;
pub mod systemd;
pub mod tail;
pub mod tailscale;
pub mod text;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use self::core::{Ctx, Shared, lock, run_periodic, spawn};
pub use self::core::Gauge;
use crate::model::event::Event;
use crate::model::proto::SourceStatus;
use crate::model::spec::{Desired, HealthCheck, NodeSpec, ServiceSpec, SourceSpec};
use crate::util::{INFO, WARN, now_ms};

pub type Emit = tokio::sync::mpsc::UnboundedSender<Event>;

/// Where a service's logs come from, decided by controller-core's runtime adapter.
#[derive(Debug, Clone)]
pub enum LogInput {
    Files(Vec<std::path::PathBuf>),
    Docker { container: String },
    None,
}

struct ServiceEntry {
    health_key: String,
    checks: Vec<health::Shared>,
    health_tasks: Vec<tokio::task::AbortHandle>,
    health_ids: Vec<String>,
    log_key: String,
    log_task: Option<tokio::task::AbortHandle>,
}

struct NodeEntry {
    spec: SourceSpec,
    task: Option<tokio::task::AbortHandle>,
}

/// All running sources of this node. Dropping it stops them.
pub struct Sources {
    node: Arc<str>,
    emit: Emit,
    shared: Arc<Shared>,
    rt: Option<tokio::runtime::Handle>,
    services: BTreeMap<String, ServiceEntry>,
    nodes: BTreeMap<String, NodeEntry>,
}

impl Drop for Sources {
    fn drop(&mut self) {
        for e in self.services.values() {
            e.health_tasks.iter().for_each(|t| t.abort());
            if let Some(t) = &e.log_task {
                t.abort();
            }
        }
        for e in self.nodes.values() {
            if let Some(t) = &e.task {
                t.abort();
            }
        }
    }
}

/// Builds a HealthCheck from a node-level `http`/`tcp`/`command` source's config.
fn node_health(spec: &SourceSpec) -> Result<HealthCheck, String> {
    let mut obj = match &spec.config {
        serde_json::Value::Object(o) => o.clone(),
        serde_json::Value::Null => Default::default(),
        _ => return Err("config must be an object".into()),
    };
    obj.insert("kind".into(), spec.kind.clone().into());
    obj.insert("interval_s".into(), spec.interval_s.into());
    serde_json::from_value(serde_json::Value::Object(obj)).map_err(|e| format!("config: {e}"))
}

fn config<T: serde::de::DeserializeOwned>(spec: &SourceSpec) -> Result<T, String> {
    let v = if spec.config.is_null() { serde_json::json!({}) } else { spec.config.clone() };
    serde_json::from_value(v).map_err(|e| format!("config: {e}"))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeLogConfig {
    paths: Vec<std::path::PathBuf>,
    #[serde(default)]
    service: Option<String>,
    #[serde(default = "plain")]
    format: String,
    #[serde(default = "yes")]
    gate: bool,
}
fn plain() -> String {
    "plain".into()
}
fn yes() -> bool {
    true
}

#[derive(serde::Deserialize)]
struct TimeoutOnly {
    #[serde(default)]
    timeout_s: Option<u64>,
}

impl Sources {
    pub fn new(node: &str, emit: Emit) -> Sources {
        Sources {
            node: node.into(),
            emit,
            shared: Arc::default(),
            rt: tokio::runtime::Handle::try_current().ok(),
            services: BTreeMap::new(),
            nodes: BTreeMap::new(),
        }
    }

    /// Reported failures that are still open survive a controller restart in `path`.
    pub fn with_open_failures(self, path: std::path::PathBuf) -> Sources {
        self.shared.load_open(path);
        self
    }

    fn close_removed(&self, gone: impl Fn(&str) -> bool) {
        for ev in self.shared.close_removed(&self.node, gone) {
            let _ = self.emit.send(ev);
        }
    }

    fn ctx(&self, id: &str, kind: &str) -> Ctx {
        Ctx::new(self.node.clone(), self.emit.clone(), self.shared.clone(), id, kind)
    }

    /// (Re)configure node-level sources from the node declaration.
    pub fn apply_node(&mut self, spec: &NodeSpec) {
        let wanted: BTreeMap<&str, &SourceSpec> = spec.sources.iter().map(|s| (s.id.as_str(), s)).collect();
        let stale: Vec<String> = self.nodes.keys().filter(|id| wanted.get(id.as_str()).is_none_or(|s| **s != self.nodes[*id].spec)).cloned().collect();
        for id in stale {
            if let Some(e) = self.nodes.remove(&id) {
                if let Some(t) = e.task {
                    t.abort();
                }
                self.shared.forget(&id);
                if wanted.get(id.as_str()).is_none_or(|s| !s.enabled || s.kind != e.spec.kind) {
                    self.close_removed(|s| s == id);
                }
                crate::log!(INFO, "sources", "node source {id} stopped");
            }
        }
        for s in &spec.sources {
            if self.nodes.contains_key(&s.id) {
                continue;
            }
            let task = self.start_node_source(s);
            self.nodes.insert(s.id.clone(), NodeEntry { spec: s.clone(), task });
        }
    }

    fn start_node_source(&self, s: &SourceSpec) -> Option<tokio::task::AbortHandle> {
        let ctx = self.ctx(&s.id, &s.kind);
        if !s.enabled {
            if let Some(st) = lock(&self.shared.statuses).get_mut(&s.id) {
                st.state = "disabled".into();
            }
            return None;
        }
        let interval = Duration::from_secs(s.interval_s.max(1) as u64);
        let timeout = Duration::from_secs(config::<TimeoutOnly>(s).ok().and_then(|t| t.timeout_s).unwrap_or(30).max(1) + 5);
        let what = format!("source {}", s.id);
        crate::log!(INFO, "sources", "starting {} source {} every {} s", s.kind, s.id, interval.as_secs());
        let has_queue = s.config.get("queue").is_some();
        let started: Result<Option<tokio::task::AbortHandle>, String> = (|| {
            Ok(match s.kind.as_str() {
                "command" if has_queue => {
                    let q = queue::CommandQueue::new(config(s)?)?;
                    spawn(&self.rt, &what, run_periodic(ctx.clone(), q, interval, timeout))
                }
                "http" | "tcp" | "command" => {
                    let h = node_health(s)?;
                    let check = health::Check {
                        ctx: ctx.clone(),
                        service: None,
                        index: 0,
                        probe: health::Probe::from_spec(&h),
                        interval,
                        machine: Arc::new(Mutex::new(health::Machine::new(h.failure_threshold, h.recovery_threshold, h.start_grace_s, now_ms()))),
                    };
                    spawn(&self.rt, &what, check.run())
                }
                "cert" => spawn(&self.rt, &what, run_periodic(ctx.clone(), cert::Cert::new(&s.id, config(s)?)?, interval, timeout)),
                "tailscale" => spawn(&self.rt, &what, run_periodic(ctx.clone(), tailscale::Tailscale::new(config(s)?), interval, timeout)),
                "systemd" => spawn(&self.rt, &what, run_periodic(ctx.clone(), systemd::Systemd::new(config(s)?)?, interval, timeout)),
                "launchd" => spawn(&self.rt, &what, run_periodic(ctx.clone(), launchd::Launchd::new(config(s)?)?, interval, timeout)),
                "caddy" => spawn(&self.rt, &what, run_periodic(ctx.clone(), metrics::Caddy::new(config(s)?), interval, timeout)),
                "prometheus" => spawn(&self.rt, &what, run_periodic(ctx.clone(), metrics::Prometheus::new(config(s)?)?, interval, timeout)),
                "log" => {
                    let c: NodeLogConfig = config(s)?;
                    let name = c.service.clone().unwrap_or_else(|| s.id.clone());
                    let p = logsrc::Processor::new(&name, false, &c.format, c.gate);
                    spawn(&self.rt, &what, logsrc::run_files(ctx.clone(), c.paths, p, logsrc::POLL))
                }
                k => return Err(format!("unknown source kind {k:?} (system/docker are controller-core; webhook/escalate are hub)")),
            })
        })();
        match started {
            Ok(t) => t,
            Err(e) => {
                crate::log!(WARN, "sources", "source {}: {e}", s.id);
                ctx.fail(&e);
                None
            }
        }
    }

    /// (Re)configure a service's health checks and log source. Called on apply and on controller start.
    pub fn apply_service(&mut self, spec: &ServiceSpec, logs: LogInput) {
        let id = spec.id.clone();
        let run_checks = spec.desired == Desired::Running;
        let health_key = format!("{run_checks}{}", serde_json::to_string(&spec.health).unwrap_or_default());
        let log_key = format!("{logs:?}{:?}", spec.logs);
        let mut entry = self.services.remove(&id).unwrap_or(ServiceEntry {
            health_key: String::new(),
            checks: vec![],
            health_tasks: vec![],
            health_ids: vec![],
            log_key: String::new(),
            log_task: None,
        });
        if entry.health_key != health_key || (entry.health_tasks.is_empty() && !entry.checks.is_empty()) {
            entry.health_tasks.drain(..).for_each(|t| t.abort());
            entry.health_ids.drain(..).for_each(|i| self.shared.forget(&i));
            entry.checks.clear();
            if run_checks {
                for (i, h) in spec.health.iter().enumerate() {
                    let sid = format!("health:{id}:{i}");
                    let machine = Arc::new(Mutex::new(health::Machine::new(h.failure_threshold, h.recovery_threshold, h.start_grace_s, now_ms())));
                    let check = health::Check {
                        ctx: self.ctx(&sid, &h.kind),
                        service: Some(id.clone()),
                        index: i,
                        probe: health::Probe::from_spec(h),
                        interval: Duration::from_secs(h.interval_s.max(1) as u64),
                        machine: machine.clone(),
                    };
                    if let Some(t) = spawn(&self.rt, &sid, check.run()) {
                        entry.health_tasks.push(t);
                    }
                    entry.checks.push(machine);
                    entry.health_ids.push(sid);
                }
            }
            let (prefix, n) = (format!("health:{id}:"), entry.checks.len());
            self.close_removed(|s| s.strip_prefix(&prefix).is_some_and(|i| i.parse::<usize>().is_ok_and(|i| i >= n)));
            crate::log!(INFO, "sources", "{id}: {n} health check(s) configured");
            entry.health_key = health_key;
        }
        if entry.log_key != log_key {
            if let Some(t) = entry.log_task.take() {
                t.abort();
            }
            let sid = format!("log:{id}");
            self.shared.forget(&sid);
            let proc = logsrc::Processor::new(&id, true, &spec.logs.format, spec.logs.gate);
            entry.log_task = match logs {
                LogInput::Files(paths) => spawn(&self.rt, &sid, logsrc::run_files(self.ctx(&sid, "log"), paths, proc, logsrc::POLL)),
                LogInput::Docker { container } => spawn(&self.rt, &sid, logsrc::run_docker(self.ctx(&sid, "log"), container, proc)),
                LogInput::None => None,
            };
            entry.log_key = log_key;
        }
        self.services.insert(id, entry);
    }

    pub fn remove_service(&mut self, id: &str) {
        if let Some(e) = self.services.remove(id) {
            e.health_tasks.iter().for_each(|t| t.abort());
            e.health_ids.iter().for_each(|i| self.shared.forget(i));
            if let Some(t) = e.log_task {
                t.abort();
            }
            let (log, prefix) = (format!("log:{id}"), format!("health:{id}:"));
            self.shared.forget(&log);
            self.close_removed(|s| s == log || s.starts_with(&prefix));
            crate::log!(INFO, "sources", "{id}: sources removed");
        }
    }

    /// controller-core reports runtime transitions so health checks restart their start grace on (re)start.
    pub fn service_started(&mut self, id: &str) {
        if let Some(e) = self.services.get(id) {
            let now = now_ms();
            for m in &e.checks {
                lock(m).restart_grace(now);
            }
        }
    }

    /// Current health per service: healthy | unhealthy | starting | unknown | none.
    pub fn health(&self, id: &str) -> String {
        let Some(e) = self.services.get(id) else { return "none".into() };
        let states: Vec<health::State> = e.checks.iter().map(|m| lock(m).state).collect();
        health::aggregate(&states).into()
    }

    pub fn statuses(&self) -> Vec<SourceStatus> {
        lock(&self.shared.statuses).values().cloned().collect()
    }

    /// Latest gauges of all sources (cert days left, queue ages, log line counters, Caddy and
    /// Prometheus series). controller-core may sample these into its metric frames.
    pub fn gauges(&self) -> Vec<Gauge> {
        lock(&self.shared.gauges).values().flatten().cloned().collect()
    }
}

#[cfg(test)]
mod tests;
