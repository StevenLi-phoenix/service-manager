//! Shared controller state on the single-threaded runtime: declarations, observed runtime state,
//! the event channel and the sources. Everything runs on one thread (`LocalSet`), so state
//! lives in `RefCell`s; a borrow is never held across an `.await`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::Config;
use super::fsutil::{mkdir_private, write_atomic};
use super::sources::{LogInput, Sources};
use crate::collect::Capability;
use crate::log;
use crate::model::event::{Event, Severity, sanitize_untrusted};
use crate::model::proto::{ServiceStatus, Snapshot};
use crate::model::spec::{Desired, NodeSpec, RuntimeKind, ServiceSpec};
use crate::util::{INFO, WARN, now_ms};

/// Crash-loop window and threshold (architecture §9: 3 crashes in 10 min).
pub const CRASH_WINDOW_MS: i64 = 10 * 60 * 1000;
pub const CRASH_LOOP_COUNT: usize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Expect {
    #[default]
    Nothing,
    /// We are stopping it: the next exit is `service.stopped`.
    Stop,
    /// We are restarting it: the next exit is silent, the next start is `service.restarted`.
    Restart,
}

/// What the controller last saw of a service's runtime (persisted in `observed.json`, so a
/// restarted controller can tell what changed while it was down).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Obs {
    /// running | exited | scheduled (job waiting for its next run) | not-loaded | crash-looping | unknown
    pub state: String,
    pub pid: Option<i32>,
    #[serde(default)]
    pub pid_start: u64,
    pub runs: Option<i64>,
    pub last_exit: Option<String>,
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<super::jobs::JobObs>,
    #[serde(skip)]
    pub crashes: VecDeque<i64>,
    #[serde(skip)]
    pub crash_loop: bool,
    #[serde(skip)]
    pub expect: Expect,
    #[serde(skip)]
    pub after_unexpected_exit: bool,
}

pub struct Svc {
    pub spec: ServiceSpec,
    pub revision: i64,
    pub obs: Obs,
}

#[derive(Serialize, Deserialize)]
pub struct CachedSpec {
    pub spec: ServiceSpec,
    pub revision: i64,
}

#[derive(Serialize, Deserialize)]
pub struct CachedNode {
    pub spec: NodeSpec,
    pub revision: i64,
}

/// An exit as observed by a runtime.
#[derive(Debug, Clone, Default)]
pub struct Exit {
    pub code: Option<i64>,
    pub signal: Option<i32>,
    /// exited | signaled | oom | not-loaded | unknown
    pub reason: String,
    pub detail: Option<String>,
}

impl Exit {
    pub fn describe(&self) -> String {
        match (self.code, self.signal) {
            (_, Some(s)) => format!("signal {s}{}", self.detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()),
            (Some(c), None) => format!("exit {c}{}", if self.reason == "oom" { " (oom)" } else { "" }),
            (None, None) => self.reason.clone(),
        }
    }
    fn clean(&self) -> bool {
        self.code == Some(0) && self.signal.is_none() && self.reason != "oom"
    }
}

pub struct Core {
    pub cfg: Config,
    pub svcs: RefCell<BTreeMap<String, Svc>>,
    pub node_spec: RefCell<Option<(NodeSpec, i64)>>,
    pub sources: RefCell<Sources>,
    emit: tokio::sync::mpsc::UnboundedSender<Event>,
    locks: RefCell<HashMap<String, Rc<tokio::sync::Mutex<()>>>>,
    /// Node capabilities for hello (collector + TCC + session).
    pub caps: RefCell<Vec<Capability>>,
    pub boot_time: Cell<u64>,
    pub spool_bytes: Cell<u64>,
    /// Full Disk Access probe result (None: could not tell / not macOS).
    pub fda: Option<bool>,
    #[cfg(target_os = "macos")]
    pub lc: crate::runtime::launchd::Launchctl,
    #[cfg(target_os = "macos")]
    pub watcher: crate::runtime::launchd::ExitWatcher,
    pub docker: super::rt_docker::Docker,
}

impl Core {
    pub fn new(
        cfg: Config,
        sources: Sources,
        emit: tokio::sync::mpsc::UnboundedSender<Event>,
        #[cfg(target_os = "macos")] watcher: crate::runtime::launchd::ExitWatcher,
    ) -> Core {
        let fda = probe_fda();
        let docker = super::rt_docker::Docker::new(&cfg);
        Core {
            #[cfg(target_os = "macos")]
            lc: crate::runtime::launchd::Launchctl::new(cfg.launchctl.clone(), &cfg.label_prefix),
            #[cfg(target_os = "macos")]
            watcher,
            docker,
            cfg,
            svcs: RefCell::new(BTreeMap::new()),
            node_spec: RefCell::new(None),
            sources: RefCell::new(sources),
            emit,
            locks: RefCell::new(HashMap::new()),
            caps: RefCell::new(Vec::new()),
            boot_time: Cell::new(0),
            spool_bytes: Cell::new(0),
            fda,
        }
    }

    pub fn source(&self, component: &str) -> String {
        format!("/service-manager/{}/{component}", self.cfg.node)
    }

    pub fn emit(&self, mut ev: Event) {
        if ev.node.is_none() {
            ev.node = Some(self.cfg.node.clone());
        }
        // Data may carry untrusted log text: the log line names the event only.
        log!(INFO, "event", "{} {} severity={:?} id={}", ev.ty, ev.service.as_deref().unwrap_or("-"), ev.severity, ev.id);
        let _ = self.emit.send(ev);
    }

    pub fn svc_event(&self, ty: &str, sev: Severity, id: &str, component: &str, data: Value) {
        let mut data = data;
        if let Value::Object(m) = &mut data {
            m.entry("links").or_insert_with(|| {
                json!({
                    "service": format!("/v1/services/{id}"),
                    "logs": format!("/v1/services/{id}/logs?tail=200"),
                    "metrics": format!("/v1/metrics/query?node={}&service={id}&from=-30m", self.cfg.node),
                })
            });
        }
        self.emit(Event::new(ty, &self.source(component), sev).node(&self.cfg.node).service(id).data(data));
    }

    /// Per-service operation lock (apply/start/stop/restart/remove never interleave).
    pub fn lock(&self, id: &str) -> Rc<tokio::sync::Mutex<()>> {
        self.locks.borrow_mut().entry(id.to_string()).or_default().clone()
    }

    pub fn runtime_of(&self, id: &str) -> Option<RuntimeKind> {
        self.svcs.borrow().get(id).map(|s| s.spec.runtime)
    }

    pub fn spec_of(&self, id: &str) -> Option<ServiceSpec> {
        self.svcs.borrow().get(id).map(|s| s.spec.clone())
    }

    pub fn obs_of(&self, id: &str) -> Option<Obs> {
        self.svcs.borrow().get(id).map(|s| s.obs.clone())
    }

    pub fn with_obs<R>(&self, id: &str, f: impl FnOnce(&mut Obs) -> R) -> Option<R> {
        self.svcs.borrow_mut().get_mut(id).map(|s| f(&mut s.obs))
    }

    pub fn log_input(&self, spec: &ServiceSpec) -> LogInput {
        match spec.runtime {
            RuntimeKind::Launchd => {
                let d = self.cfg.service_logs(&spec.id);
                LogInput::Files(vec![d.join("stdout.log"), d.join("stderr.log")])
            }
            RuntimeKind::Docker => LogInput::Docker { container: super::rt_docker::container_name(spec) },
        }
    }

    // ------------------------------------------------------------ persistence

    pub fn save_spec(&self, spec: &ServiceSpec, revision: i64) -> std::io::Result<()> {
        let dir = self.cfg.service_dir(&spec.id);
        mkdir_private(&self.cfg.state_dir.join("services"))?;
        mkdir_private(&dir)?;
        let c = CachedSpec { spec: spec.clone(), revision };
        write_atomic(&dir.join("spec.json"), &serde_json::to_vec_pretty(&c)?, 0o600)
    }

    pub fn save_obs(&self, id: &str) {
        let Some(obs) = self.obs_of(id) else { return };
        let dir = self.cfg.service_dir(id);
        if !dir.exists() {
            return;
        }
        if let Err(e) = serde_json::to_vec(&obs).map_err(std::io::Error::other).and_then(|b| write_atomic(&dir.join("observed.json"), &b, 0o600)) {
            log!(WARN, "controller", "{id}: saving observed.json: {e}");
        }
    }

    /// Loads cached declarations (`services/*/spec.json`, `node.json`) so services are managed
    /// with the hub down. Returns the ids loaded.
    pub fn load_cache(&self) -> Vec<String> {
        let mut ids = vec![];
        let dir = self.cfg.state_dir.join("services");
        let Ok(rd) = std::fs::read_dir(&dir) else { return ids };
        for e in rd.flatten() {
            let p = e.path().join("spec.json");
            let Ok(raw) = std::fs::read(&p) else { continue };
            let c: CachedSpec = match serde_json::from_slice(&raw) {
                Ok(c) => c,
                Err(err) => {
                    log!(WARN, "controller", "{}: {err}; ignoring", p.display());
                    continue;
                }
            };
            if c.spec.validate().is_err() || c.spec.node != self.cfg.node {
                log!(WARN, "controller", "{}: not a valid declaration for node {}; ignoring", p.display(), self.cfg.node);
                continue;
            }
            let obs: Obs = std::fs::read(e.path().join("observed.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            ids.push(c.spec.id.clone());
            self.svcs.borrow_mut().insert(c.spec.id.clone(), Svc { spec: c.spec, revision: c.revision, obs });
        }
        if let Some(n) = std::fs::read(self.cfg.state_dir.join("node.json")).ok().and_then(|b| serde_json::from_slice::<CachedNode>(&b).ok()) {
            *self.node_spec.borrow_mut() = Some((n.spec, n.revision));
        }
        ids.sort();
        ids
    }

    // ------------------------------------------------------------ transitions

    /// A runtime saw the service's process exit. Emits stopped / exited / crashed /
    /// crash_loop according to what we expected (architecture §10.1: `stopped` only for
    /// expected stops).
    pub fn record_exit(&self, id: &str, exit: Exit, component: &str, stderr_tail: Option<String>) {
        self.record_exits(id, exit, 1, component, stderr_tail);
    }

    /// `record_exit` for `n` runs that ended since the last look, of which only the last exit is known.
    pub fn record_exits(&self, id: &str, exit: Exit, n: usize, component: &str, stderr_tail: Option<String>) {
        let now = now_ms();
        let mut evs: Vec<(&str, Severity, Value)> = vec![];
        {
            let mut svcs = self.svcs.borrow_mut();
            let Some(s) = svcs.get_mut(id) else { return };
            let o = &mut s.obs;
            o.pid = None;
            o.pid_start = 0;
            o.last_exit = Some(exit.describe());
            o.state = super::jobs::idle_state(&s.spec).into();
            let base = json!({"exit_code": exit.code, "signal": exit.signal, "reason": exit.reason, "runs": o.runs});
            match o.expect {
                Expect::Stop => {
                    o.expect = Expect::Nothing;
                    evs.push(("service.stopped", Severity::Info, base));
                }
                Expect::Restart => {}
                Expect::Nothing if s.spec.desired == Desired::Stopped => {
                    evs.push(("service.stopped", Severity::Info, base));
                }
                // A scheduled run ended: `jobs::finish` reports the result.
                Expect::Nothing if s.spec.schedule.is_some() => {}
                Expect::Nothing => {
                    o.after_unexpected_exit = true;
                    if exit.clean() {
                        evs.push(("service.exited", Severity::Info, base));
                    } else {
                        // Bounded: beyond the threshold more entries say nothing new.
                        o.crashes.extend(std::iter::repeat_n(now, n.clamp(1, 1000)));
                        while o.crashes.front().is_some_and(|t| now - t > CRASH_WINDOW_MS) {
                            o.crashes.pop_front();
                        }
                        let mut data = base;
                        data["restarts_10m"] = json!(o.crashes.len().saturating_sub(1));
                        if let Some(t) = &stderr_tail {
                            data["untrusted"] = json!({"last_stderr": sanitize_untrusted(t, 4096)});
                        }
                        evs.push(("service.crashed", Severity::Error, data));
                        if o.crashes.len() >= CRASH_LOOP_COUNT {
                            o.state = "crash-looping".into();
                            if !o.crash_loop {
                                o.crash_loop = true;
                                evs.push(("service.crash_loop", Severity::Error, json!({"crashes_10m": o.crashes.len(), "last_exit": o.last_exit})));
                            }
                        }
                    }
                }
            }
        }
        for (ty, sev, data) in evs {
            self.svc_event(ty, sev, id, component, data);
        }
        self.save_obs(id);
    }

    /// A runtime saw a new process (pid) for the service.
    pub fn record_start(&self, id: &str, pid: i32, pid_start: u64, started_at_ms: Option<i64>, runs: Option<i64>, component: &str) {
        let ev;
        {
            let mut svcs = self.svcs.borrow_mut();
            let Some(s) = svcs.get_mut(id) else { return };
            let o = &mut s.obs;
            if o.pid == Some(pid) && o.pid_start == pid_start {
                return;
            }
            let prev_runs = o.runs;
            o.pid = Some(pid);
            o.pid_start = pid_start;
            o.started_at_ms = started_at_ms.or(Some(now_ms()));
            if runs.is_some() {
                o.runs = runs;
            }
            o.state = if o.crash_loop { "crash-looping".into() } else { "running".into() };
            let data = json!({"pid": pid, "runs": o.runs, "previous_runs": prev_runs});
            ev = match (o.expect, o.after_unexpected_exit) {
                (Expect::Restart, _) => ("service.restarted", with(data, "cause", "requested")),
                (_, true) => ("service.restarted", with(data, "cause", "restart-policy")),
                _ => ("service.started", data),
            };
            if o.expect == Expect::Restart {
                o.expect = Expect::Nothing;
            }
            o.after_unexpected_exit = false;
        }
        self.svc_event(ev.0, Severity::Info, id, component, ev.1);
        self.sources.borrow_mut().service_started(id);
        self.save_obs(id);
    }

    /// Ends a crash loop after a quiet window; called from the periodic reconcile.
    pub fn age_crashes(&self) {
        let now = now_ms();
        for s in self.svcs.borrow_mut().values_mut() {
            let o = &mut s.obs;
            while o.crashes.front().is_some_and(|t| now - t > CRASH_WINDOW_MS) {
                o.crashes.pop_front();
            }
            if o.crash_loop && o.crashes.is_empty() {
                o.crash_loop = false;
                if o.state == "crash-looping" {
                    o.state = if o.pid.is_some() { "running".into() } else { "exited".into() };
                }
            }
        }
    }

    pub fn set_state(&self, id: &str, state: &str) {
        let changed = self.with_obs(id, |o| {
            let c = o.state != state;
            o.state = state.into();
            c
        });
        if changed == Some(true) {
            self.save_obs(id);
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let sources = self.sources.borrow();
        let services = self
            .svcs
            .borrow()
            .values()
            .map(|s| ServiceStatus {
                id: s.spec.id.clone(),
                managed: true,
                desired: match s.spec.desired {
                    Desired::Running => "running".into(),
                    Desired::Stopped => "stopped".into(),
                },
                runtime_state: if s.obs.state.is_empty() { "unknown".into() } else { s.obs.state.clone() },
                health: match (&s.spec.schedule, &s.obs.job) {
                    (Some(_), Some(j)) => j.health().into(),
                    (Some(_), None) => "unknown".into(),
                    (None, _) => sources.health(&s.spec.id),
                },
                pid: s.obs.pid.map(|p| p as i64),
                restarts: if s.spec.schedule.is_some() { None } else { s.obs.runs.map(|r| (r - 1).max(0)) },
                last_exit: s.obs.last_exit.clone(),
                started_at_ms: if s.obs.pid.is_some() { s.obs.started_at_ms } else { None },
                spec_revision: Some(s.revision),
                last_run_ms: s.obs.job.as_ref().and_then(|j| j.last_run_ms),
                last_success_ms: s.obs.job.as_ref().and_then(|j| j.last_success_ms),
            })
            .collect();
        Snapshot { services, sources: sources.statuses() }
    }
}

fn with(mut v: Value, k: &str, val: &str) -> Value {
    v[k] = json!(val);
    v
}

/// Full Disk Access: list a directory that only FDA unlocks and that never prompts
/// (`~/Library/Safari`; removable volumes would block on a TCC prompt, phase0-tcc.md).
fn probe_fda() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        match std::fs::read_dir(crate::paths::home().join("Library/Safari")) {
            Ok(_) => Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some(false),
            Err(_) => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}
