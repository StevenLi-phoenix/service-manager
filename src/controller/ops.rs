//! Service operations, dispatched by runtime: apply / remove / start / stop / restart.
//! Each takes the service's lock, so operations on one service never interleave.

use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};

use super::config::RESERVED_IDS;
use super::core::Core;
use crate::log;
use crate::model::event::sanitize_untrusted;
use crate::model::spec::{Desired, RuntimeKind, ServiceSpec};
use crate::util::INFO;

#[derive(Debug)]
pub struct OpError {
    /// error | rejected
    pub status: &'static str,
    pub msg: String,
}

impl OpError {
    pub fn error(msg: impl Into<String>) -> OpError {
        OpError { status: "error", msg: msg.into() }
    }
    pub fn rejected(msg: impl Into<String>) -> OpError {
        OpError { status: "rejected", msg: msg.into() }
    }
}

impl From<String> for OpError {
    fn from(s: String) -> OpError {
        OpError::error(s)
    }
}

impl From<std::io::Error> for OpError {
    fn from(e: std::io::Error) -> OpError {
        OpError::error(e.to_string())
    }
}

pub type OpResult = Result<Value, OpError>;

/// `stop.pre`: the drain precondition. Exit 0 lets the stop/restart proceed; anything else
/// rejects it (architecture §10.4). Runs with the service's declared environment, 60 s limit.
pub async fn run_pre(spec: &ServiceSpec) -> Result<(), OpError> {
    let Some((prog, args)) = spec.stop.pre.split_first() else { return Ok(()) };
    let mut c = tokio::process::Command::new(prog);
    c.args(args).env_clear().envs(&spec.exec.env).kill_on_drop(true);
    if !spec.exec.env.contains_key("PATH") {
        c.env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
    }
    if let Some(w) = &spec.exec.workdir {
        c.current_dir(w);
    }
    let t0 = std::time::Instant::now();
    let out = tokio::time::timeout(Duration::from_secs(60), c.output())
        .await
        .map_err(|_| OpError::rejected("stop.pre timed out after 60 s"))?
        .map_err(|e| OpError::rejected(format!("stop.pre {prog}: {e}")))?;
    log!(INFO, "ops", "{}: stop.pre -> {:?} in {} ms", spec.id, out.status.code(), t0.elapsed().as_millis());
    if out.status.success() {
        return Ok(());
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Err(OpError::rejected(format!(
        "stop.pre refused (exit {}): {}",
        out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
        sanitize_untrusted(text.trim(), 500)
    )))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// Polls until `pid` (with start time `start`, if known) no longer exists.
pub async fn wait_gone(pid: i32, start: Option<u64>, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let alive = crate::procutil::ident(pid).is_some_and(|i| start.is_none_or(|s| s == i.start));
        if !alive {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn check_spec(core: &Core, spec: &ServiceSpec) -> Result<(), OpError> {
    spec.validate().map_err(OpError::rejected)?;
    if spec.node != core.cfg.node {
        return Err(OpError::rejected(format!("{} is declared for node {:?}, this is {:?}", spec.id, spec.node, core.cfg.node)));
    }
    if RESERVED_IDS.contains(&spec.id.as_str()) {
        return Err(OpError::rejected(format!("service id {:?} is reserved", spec.id)));
    }
    if let Some(old) = core.spec_of(&spec.id) {
        if old.runtime != spec.runtime {
            return Err(OpError::rejected(format!("{}: runtime changed from {:?} to {:?}; remove the service first", spec.id, old.runtime, spec.runtime)));
        }
    }
    Ok(())
}

fn not_here(rt: RuntimeKind) -> OpError {
    OpError::rejected(format!("{rt:?} runtime is not available on this node"))
}

/// Creates or updates a service (idempotent). The declaration is cached first, so the controller
/// keeps managing it with the hub down even if converging fails.
pub async fn apply(core: &Rc<Core>, spec: ServiceSpec, revision: i64) -> OpResult {
    check_spec(core, &spec)?;
    let lock = core.lock(&spec.id);
    let _g = lock.lock().await;
    core.save_spec(&spec, revision)?;
    {
        let mut svcs = core.svcs.borrow_mut();
        match svcs.get_mut(&spec.id) {
            Some(s) => {
                s.spec = spec.clone();
                s.revision = revision;
            }
            None => {
                svcs.insert(spec.id.clone(), super::core::Svc { spec: spec.clone(), revision, obs: Default::default() });
            }
        }
    }
    core.sources.borrow_mut().apply_service(&spec, core.log_input(&spec));
    if spec.tcc.iter().any(|t| t == "fda") && core.fda == Some(false) {
        core.svc_event(
            "node.tcc_missing",
            crate::model::event::Severity::Warning,
            &spec.id,
            "controller",
            json!({"permission": "fda", "hint": "System Settings → Privacy & Security → Full Disk Access → add the service-manager binary"}),
        );
    }
    let out = match spec.runtime {
        #[cfg(target_os = "macos")]
        RuntimeKind::Launchd => super::rt_launchd::apply(core, &spec).await,
        RuntimeKind::Docker => super::rt_docker::apply(core, &spec, revision).await,
        #[allow(unreachable_patterns)]
        rt => Err(not_here(rt)),
    }?;
    Ok(json!({"id": spec.id, "revision": revision, "result": out}))
}

pub async fn remove(core: &Rc<Core>, id: &str) -> OpResult {
    let Some(rt) = core.runtime_of(id) else { return Ok(json!({"id": id, "result": "not managed"})) };
    let lock = core.lock(id);
    let _g = lock.lock().await;
    let out = match rt {
        #[cfg(target_os = "macos")]
        RuntimeKind::Launchd => super::rt_launchd::remove(core, id).await,
        RuntimeKind::Docker => super::rt_docker::remove(core, id).await,
        #[allow(unreachable_patterns)]
        rt => Err(not_here(rt)),
    }?;
    core.sources.borrow_mut().remove_service(id);
    core.svcs.borrow_mut().remove(id);
    let dir = core.cfg.service_dir(id);
    for f in ["spec.json", "observed.json", "launch.json", "run.json", "last_run.json"] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    let _ = std::fs::remove_dir(&dir);
    log!(INFO, "ops", "{id}: removed (logs and secrets kept)");
    Ok(json!({"id": id, "result": out}))
}

/// Start/stop also record the new desired state in the cached declaration, so the snapshot
/// shows a stopped service as stopped on purpose (not as drift) until the next apply, and turn its
/// health checks off and on with it: a stopped service is not unhealthy.
fn set_desired(core: &Core, id: &str, d: Desired) {
    let saved = {
        let mut svcs = core.svcs.borrow_mut();
        let Some(s) = svcs.get_mut(id) else { return };
        if s.spec.desired == d {
            return;
        }
        s.spec.desired = d;
        (s.spec.clone(), s.revision)
    };
    let _ = core.save_spec(&saved.0, saved.1);
    core.sources.borrow_mut().apply_service(&saved.0, core.log_input(&saved.0));
}

pub async fn start(core: &Rc<Core>, id: &str) -> OpResult {
    let rt = core.runtime_of(id).ok_or_else(|| OpError::rejected(format!("{id} is not managed on this node")))?;
    let lock = core.lock(id);
    let _g = lock.lock().await;
    set_desired(core, id, Desired::Running);
    match rt {
        #[cfg(target_os = "macos")]
        RuntimeKind::Launchd => super::rt_launchd::start(core, id).await,
        RuntimeKind::Docker => super::rt_docker::start(core, id).await,
        #[allow(unreachable_patterns)]
        rt => Err(not_here(rt)),
    }
}

pub async fn stop(core: &Rc<Core>, id: &str) -> OpResult {
    let rt = core.runtime_of(id).ok_or_else(|| OpError::rejected(format!("{id} is not managed on this node")))?;
    let lock = core.lock(id);
    let _g = lock.lock().await;
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    run_pre(&spec).await?;
    set_desired(core, id, Desired::Stopped);
    match rt {
        #[cfg(target_os = "macos")]
        RuntimeKind::Launchd => super::rt_launchd::stop(core, id).await,
        RuntimeKind::Docker => super::rt_docker::stop(core, id).await,
        #[allow(unreachable_patterns)]
        rt => Err(not_here(rt)),
    }
}

pub async fn restart(core: &Rc<Core>, id: &str) -> OpResult {
    let rt = core.runtime_of(id).ok_or_else(|| OpError::rejected(format!("{id} is not managed on this node")))?;
    let lock = core.lock(id);
    let _g = lock.lock().await;
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    run_pre(&spec).await?;
    set_desired(core, id, Desired::Running);
    match rt {
        #[cfg(target_os = "macos")]
        RuntimeKind::Launchd => super::rt_launchd::restart(core, id).await,
        RuntimeKind::Docker => super::rt_docker::restart(core, id).await,
        #[allow(unreachable_patterns)]
        rt => Err(not_here(rt)),
    }
}
