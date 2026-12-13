//! Docker runtime (Linux, architecture §5.3): declarations become `service-manager-<id>`
//! containers (or adopt an existing container by name), lifecycle via the Engine API,
//! observation via the event stream plus a 60 s inspect reconcile (dockerd keeps only 256
//! events, so the reconcile is the source of truth; phase0-docker.md).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};

use super::config::Config;
use super::core::{Core, Exit, Expect};
use super::ops::{OpError, OpResult};
use crate::log;
use crate::model::event::{Severity, parse_rfc3339_ms, sanitize_untrusted};
use crate::model::spec::{Desired, RuntimeKind, ServiceSpec};
use crate::runtime::container::{HASH_LABEL, Policy, create_body, managed_name};
use crate::runtime::docker::{Client, Inspect, qenc};
use crate::runtime::reconcile::{CState, Reconciler};
use crate::util::{DEBUG, INFO, WARN};

const C: &str = "docker";

pub struct Docker {
    sock: std::path::PathBuf,
    policy: Policy,
    client: RefCell<Option<Client>>,
    recon: RefCell<Reconciler>,
}

pub fn container_name(spec: &ServiceSpec) -> String {
    spec.docker.container.clone().unwrap_or_else(|| managed_name(&spec.id))
}

fn adopted(spec: &ServiceSpec) -> bool {
    spec.docker.container.is_some()
}

impl Docker {
    pub fn new(cfg: &Config) -> Docker {
        Docker {
            sock: cfg.docker_socket(),
            policy: Policy { volume_roots: cfg.docker.volume_roots.clone(), devices: cfg.docker.devices.clone(), cap_add: cfg.docker.cap_add.clone() },
            client: RefCell::new(None),
            recon: RefCell::new(Reconciler::default()),
        }
    }

    /// A client with the negotiated API version (pings once, then cached).
    pub async fn client(&self) -> Result<Client, String> {
        if let Some(c) = self.client.borrow().clone() {
            return Ok(c);
        }
        let mut c = Client::new(&self.sock);
        let v = c.ping().await?;
        log!(INFO, "docker", "connected to {} (API {v})", self.sock.display());
        *self.client.borrow_mut() = Some(c.clone());
        Ok(c)
    }

    fn reset(&self) {
        *self.client.borrow_mut() = None;
    }
}

fn docker_ids(core: &Core) -> Vec<String> {
    core.svcs.borrow().values().filter(|s| s.spec.runtime == RuntimeKind::Docker).map(|s| s.spec.id.clone()).collect()
}

fn read_secrets(core: &Core, spec: &ServiceSpec) -> Result<Vec<(String, String)>, OpError> {
    let mut out = vec![];
    let mut missing = vec![];
    for n in &spec.exec.secrets {
        match super::fsutil::read_owner_only(&core.cfg.secret_dir(&spec.id).join(n)) {
            Ok(v) if !v.is_empty() => out.push((n.clone(), String::from_utf8(v).map_err(|_| OpError::error(format!("secret {n} is not UTF-8")))?)),
            _ => missing.push(n.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(OpError::rejected(format!("missing secrets: {} (service-manager secret set {} <NAME>)", missing.join(", "), spec.id)));
    }
    Ok(out)
}

/// Feeds one inspect into the reconciler and turns its transitions into service events.
fn observe(core: &Core, id: &str, i: &Inspect) {
    let st = CState::from(i);
    let evs = core.docker.recon.borrow_mut().observe(&i.id, st.clone());
    core.with_obs(id, |o| o.container = Some(i.id.clone()));
    for e in evs {
        match e["kind"].as_str().unwrap_or("") {
            "service.discovered" => {
                core.with_obs(id, |o| {
                    o.runs = Some(st.restart_count + 1);
                    if st.running {
                        o.pid = Some(st.pid as i32);
                        o.started_at_ms = parse_rfc3339_ms(&st.started_at);
                        o.state = "running".into();
                    } else {
                        o.pid = None;
                        o.state = "exited".into();
                        o.last_exit = Some(format!("exit {}", st.exit_code));
                    }
                });
                core.sources.borrow_mut().service_started(id);
                core.save_obs(id);
            }
            "service.exited" => {
                // The reconciler only reports exits of containers it saw before; make sure
                // record_exit sees a pid even if we never caught it running.
                core.with_obs(id, |o| {
                    if o.pid.is_none() {
                        o.pid = Some(0);
                    }
                });
                let exit = Exit { code: Some(st.exit_code), signal: None, reason: if st.oom_killed { "oom".into() } else { "exited".into() }, detail: None };
                core.record_exit(id, exit, C, None);
            }
            "service.restarted" => {
                core.with_obs(id, |o| o.runs = Some(st.restart_count + 1));
            }
            "service.started" if st.running => {
                core.record_start(id, st.pid as i32, parse_rfc3339_ms(&st.started_at).unwrap_or(0) as u64, parse_rfc3339_ms(&st.started_at), Some(st.restart_count + 1), C);
            }
            k => log!(DEBUG, "docker", "{id}: {k}"),
        }
    }
    if !st.running {
        core.set_state(id, if core.obs_of(id).is_some_and(|o| o.crash_loop) { "crash-looping" } else { "exited" });
    }
}

async fn inspect_and_observe(core: &Core, c: &Client, id: &str) -> Result<Option<Inspect>, String> {
    let Some(spec) = core.spec_of(id) else { return Ok(None) };
    match c.inspect_opt(&container_name(&spec)).await? {
        Some(i) => {
            observe(core, id, &i);
            Ok(Some(i))
        }
        None => {
            if core.obs_of(id).is_some_and(|o| o.pid.is_some()) {
                core.record_exit(id, Exit { reason: "not-loaded".into(), ..Default::default() }, C, None);
            }
            core.set_state(id, "not-loaded");
            Ok(None)
        }
    }
}

pub async fn reconcile(core: &Rc<Core>) -> Result<(), String> {
    let ids = docker_ids(core);
    if ids.is_empty() {
        return Ok(());
    }
    let c = core.docker.client().await?;
    let mut present = HashSet::new();
    for id in &ids {
        if let Some(i) = inspect_and_observe(core, &c, id).await? {
            present.insert(i.id);
        }
    }
    core.docker.recon.borrow_mut().remove_missing(&present);
    Ok(())
}

/// Event stream + 60 s reconcile, reconnecting with backoff (0.5 s doubling to 8 s).
pub async fn observe_loop(core: Rc<Core>) {
    let mut backoff = Duration::from_millis(500);
    loop {
        if docker_ids(&core).is_empty() {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        if let Err(e) = reconcile(&core).await {
            log!(WARN, "docker", "reconcile: {e}; retrying in {} ms", backoff.as_millis());
            core.docker.reset();
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(8));
            continue;
        }
        backoff = Duration::from_millis(500);
        let Ok(c) = core.docker.client().await else { continue };
        let mut stream = match c.events(Some(crate::util::now_ms() / 1000 - 1), None, None).await {
            Ok(s) => s,
            Err(e) => {
                log!(WARN, "docker", "events: {e}");
                core.docker.reset();
                tokio::time::sleep(backoff).await;
                continue;
            }
        };
        let mut next = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            tokio::select! {
                ev = stream.next() => match ev {
                    Ok(Some(ev)) => {
                        let name = ev.actor.attributes.get("name").cloned().unwrap_or_default();
                        let id = core.svcs.borrow().values().find(|s| s.spec.runtime == RuntimeKind::Docker && container_name(&s.spec) == name).map(|s| s.spec.id.clone());
                        if let Some(id) = id {
                            log!(DEBUG, "docker", "{id}: event {}", ev.action);
                            if let Err(e) = inspect_and_observe(&core, &c, &id).await {
                                log!(WARN, "docker", "{id}: {e}");
                            }
                        }
                    }
                    Ok(None) | Err(_) => {
                        log!(WARN, "docker", "event stream ended; reconnecting");
                        core.docker.reset();
                        break;
                    }
                },
                _ = tokio::time::sleep_until(next) => {
                    if let Err(e) = reconcile(&core).await {
                        log!(WARN, "docker", "reconcile: {e}");
                    }
                    core.age_crashes();
                    next = tokio::time::Instant::now() + Duration::from_secs(60);
                }
            }
        }
    }
}

async fn ensure_image(c: &Client, image: &str) -> Result<(), String> {
    let digest = image.rsplit_once('@').map(|x| x.1).unwrap_or("");
    let path = format!("/images/{}/json", qenc(image));
    let (st, _) = c.call("GET", &path, None, 1 << 20).await?;
    if st == 404 {
        let t0 = std::time::Instant::now();
        let b = c.call_ok("POST", &format!("/images/create?fromImage={}", qenc(image)), None, &[]).await?;
        // The pull answers 200 and reports failures inside the progress stream.
        for line in String::from_utf8_lossy(&b).lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if let Some(e) = v["error"].as_str() {
                    return Err(format!("pull {image}: {}", sanitize_untrusted(e, 300)));
                }
            }
        }
        log!(INFO, "docker", "pulled {image} in {} ms", t0.elapsed().as_millis());
    }
    let b = c.call_ok("GET", &path, None, &[]).await?;
    let v: Value = serde_json::from_slice(&b).map_err(|e| format!("image inspect: {e}"))?;
    let ok = v["RepoDigests"].as_array().is_some_and(|a| a.iter().any(|d| d.as_str().is_some_and(|d| d.ends_with(digest))));
    if !ok {
        return Err(format!("image {image}: RepoDigests {} does not contain {digest}", v["RepoDigests"]));
    }
    Ok(())
}

async fn rm(c: &Client, name: &str) -> Result<(), String> {
    c.call_ok("DELETE", &format!("/containers/{}?force=1", qenc(name)), None, &[404]).await.map(|_| ())
}

pub async fn apply(core: &Rc<Core>, spec: &ServiceSpec, revision: i64) -> OpResult {
    let id = &spec.id;
    let c = core.docker.client().await?;
    if adopted(spec) {
        crate::runtime::container::check(spec, &core.docker.policy).map_err(OpError::rejected)?;
        let name = container_name(spec);
        let i = c.inspect_opt(&name).await?.ok_or_else(|| OpError::rejected(format!("container {name:?} does not exist")))?;
        observe(core, id, &i);
        let action = converge(core, &c, spec, &i).await?;
        return Ok(json!({"action": action, "container": name, "adopted": true}));
    }
    let secrets = read_secrets(core, spec)?;
    let (body, hash) = create_body(spec, revision, &secrets, &core.docker.policy).map_err(OpError::rejected)?;
    let name = managed_name(id);
    let cur = c.inspect_opt(&name).await?;
    if let Some(i) = &cur {
        if i.config.labels.get(HASH_LABEL) == Some(&hash) {
            observe(core, id, i);
            let action = converge(core, &c, spec, i).await?;
            return Ok(json!({"action": action, "container": name, "spec_hash": hash}));
        }
    }
    // Deploy: pull + verify digest → stop old → rename to .prev → create + start new → gate
    // → remove .prev; on failure put the old one back (architecture §5.3).
    let corr = format!("deploy-{id}-{revision}");
    let ev = |ty: &str, sev: Severity, data: Value| {
        core.emit(
            crate::model::event::Event::new(ty, &core.source(C), sev).node(&core.cfg.node).service(id).correlation(&corr).data(data),
        )
    };
    ev("deployment.started", Severity::Info, json!({"revision": revision, "image": spec.docker.image, "spec_hash": hash}));
    let image = spec.docker.image.clone().unwrap_or_default();
    if let Err(e) = ensure_image(&c, &image).await {
        ev("deployment.failed", Severity::Error, json!({"revision": revision, "stage": "image", "error": e}));
        return Err(OpError::error(e));
    }
    let prev = format!("{name}.prev");
    let had_old = cur.is_some();
    let old_running = cur.as_ref().is_some_and(|i| i.state.running);
    if had_old {
        if old_running {
            super::ops::run_pre(spec).await?;
            core.with_obs(id, |o| o.expect = Expect::Restart);
            c.call_ok("POST", &format!("/containers/{}/stop?t={}", qenc(&name), spec.launchd.stop_timeout_s), None, &[304]).await?;
        }
        rm(&c, &prev).await?;
        c.call_ok("POST", &format!("/containers/{}/rename?name={}", qenc(&name), qenc(&prev)), None, &[]).await?;
    }
    let result: Result<String, String> = async {
        let b = c.call_ok("POST", &format!("/containers/create?name={}", qenc(&name)), Some(&body), &[]).await?;
        let new_id = serde_json::from_slice::<Value>(&b).ok().and_then(|v| v["Id"].as_str().map(str::to_string)).unwrap_or_default();
        if spec.desired == Desired::Running {
            c.call_ok("POST", &format!("/containers/{}/start", qenc(&new_id)), None, &[304]).await?;
            // Gate: still running after 3 s (health checks run separately and report events).
            tokio::time::sleep(Duration::from_secs(3)).await;
            let i = c.inspect(&new_id).await?;
            if !i.state.running {
                return Err(format!("container exited during the start gate (exit {})", i.state.exit_code));
            }
        }
        Ok(new_id)
    }
    .await;
    match result {
        Ok(new_id) => {
            if had_old {
                rm(&c, &prev).await?;
            }
            if let Some(i) = c.inspect_opt(&new_id).await? {
                observe(core, id, &i);
            }
            ev("deployment.completed", Severity::Info, json!({"revision": revision, "container": new_id.get(..12), "spec_hash": hash}));
            Ok(json!({"action": if had_old { "redeployed" } else { "created" }, "container": name, "spec_hash": hash}))
        }
        Err(e) => {
            log!(WARN, "docker", "{id}: deploy failed: {e}; rolling back");
            let _ = rm(&c, &name).await;
            ev("deployment.failed", Severity::Error, json!({"revision": revision, "stage": "start", "error": e}));
            if had_old {
                let rb: Result<(), String> = async {
                    c.call_ok("POST", &format!("/containers/{}/rename?name={}", qenc(&prev), qenc(&name)), None, &[]).await?;
                    if old_running {
                        c.call_ok("POST", &format!("/containers/{}/start", qenc(&name)), None, &[304]).await?;
                    }
                    Ok(())
                }
                .await;
                ev("deployment.rolled_back", if rb.is_ok() { Severity::Warning } else { Severity::Critical }, json!({"revision": revision, "ok": rb.is_ok(), "error": rb.err()}));
            }
            core.with_obs(id, |o| o.expect = Expect::Nothing);
            let _ = inspect_and_observe(core, &c, id).await;
            Err(OpError::error(format!("deploy failed: {e}")))
        }
    }
}

/// Brings an existing container to the declared desired state.
async fn converge(core: &Rc<Core>, c: &Client, spec: &ServiceSpec, i: &Inspect) -> Result<&'static str, OpError> {
    let name = container_name(spec);
    match (spec.desired, i.state.running) {
        (Desired::Running, false) => {
            c.call_ok("POST", &format!("/containers/{}/start", qenc(&name)), None, &[304]).await?;
            inspect_and_observe(core, c, &spec.id).await?;
            Ok("started")
        }
        (Desired::Stopped, true) => {
            super::ops::run_pre(spec).await?;
            stop(core, &spec.id).await?;
            Ok("stopped")
        }
        _ => Ok("unchanged"),
    }
}

pub async fn start(core: &Rc<Core>, id: &str) -> OpResult {
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    let c = core.docker.client().await?;
    c.call_ok("POST", &format!("/containers/{}/start", qenc(&container_name(&spec))), None, &[304]).await?;
    let i = inspect_and_observe(core, &c, id).await?;
    Ok(json!({"action": "started", "running": i.map(|i| i.state.running)}))
}

pub async fn stop(core: &Rc<Core>, id: &str) -> OpResult {
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    let c = core.docker.client().await?;
    core.with_obs(id, |o| o.expect = Expect::Stop);
    let r = c.call_ok("POST", &format!("/containers/{}/stop?t={}", qenc(&container_name(&spec)), spec.launchd.stop_timeout_s), None, &[304]).await;
    let _ = inspect_and_observe(core, &c, id).await;
    core.with_obs(id, |o| o.expect = Expect::Nothing);
    r?;
    Ok(json!({"action": "stopped"}))
}

pub async fn restart(core: &Rc<Core>, id: &str) -> OpResult {
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    let c = core.docker.client().await?;
    core.with_obs(id, |o| o.expect = Expect::Restart);
    let r = c.call_ok("POST", &format!("/containers/{}/restart?t={}", qenc(&container_name(&spec)), spec.launchd.stop_timeout_s), None, &[]).await;
    let i = inspect_and_observe(core, &c, id).await;
    core.with_obs(id, |o| o.expect = Expect::Nothing);
    r?;
    Ok(json!({"action": "restarted", "running": i?.map(|i| i.state.running)}))
}

pub async fn remove(core: &Rc<Core>, id: &str) -> OpResult {
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    if adopted(&spec) {
        return Ok(json!({"action": "forgotten (adopted container left as is)"}));
    }
    let c = core.docker.client().await?;
    let name = managed_name(id);
    core.with_obs(id, |o| o.expect = Expect::Stop);
    let _ = c.call_ok("POST", &format!("/containers/{}/stop?t={}", qenc(&name), spec.launchd.stop_timeout_s), None, &[304, 404]).await;
    rm(&c, &name).await?;
    rm(&c, &format!("{name}.prev")).await?;
    Ok(json!({"action": "removed", "container": name}))
}

/// Logs via `GET /containers/<name>/logs` (demultiplexed), same shape as the file query.
pub async fn logs(core: &Rc<Core>, id: &str, q: &super::logs::Query) -> OpResult {
    let spec = core.spec_of(id).ok_or_else(|| OpError::rejected(format!("{id} is not managed here")))?;
    let c = core.docker.client().await?;
    let tail = if q.grep.is_some() { 10_000 } else { q.tail.clamp(1, 10_000) };
    let mut path = format!("/containers/{}/logs?stdout=1&stderr=1&tail={tail}", qenc(&container_name(&spec)));
    if let Some(s) = q.since_ms {
        path.push_str(&format!("&since={}", s / 1000));
    }
    let (st, b) = c.call("GET", &path, None, 32 << 20).await?;
    if !(200..300).contains(&st) {
        return Err(OpError::error(format!("logs: HTTP {st}: {}", String::from_utf8_lossy(&b).trim())));
    }
    let (out, err) = crate::runtime::container::demux(&b);
    let mut chunk = super::logs::Chunk::default();
    let budget = q.max_bytes.max(256) / 2;
    for (name, text) in [("stdout", out), ("stderr", err)] {
        let mut lines: Vec<String> = vec![];
        let mut bytes = 0;
        for l in text.lines().rev() {
            if q.grep.as_deref().is_some_and(|g| !l.contains(g)) {
                continue;
            }
            let l = sanitize_untrusted(l, 4096);
            if bytes + l.len() + 1 > budget {
                chunk.truncated = true;
                break;
            }
            bytes += l.len() + 1;
            lines.push(l);
            if lines.len() >= q.tail.clamp(1, 10_000) {
                break;
            }
        }
        lines.reverse();
        chunk.streams.insert(name.into(), lines);
    }
    Ok(serde_json::to_value(chunk).unwrap_or_default())
}

/// cgroup v2 usage of each running docker service (Linux).
#[cfg(target_os = "linux")]
pub fn usage(core: &Core) -> std::collections::HashMap<String, crate::runtime::cgroup::Sample> {
    let pids: Vec<(String, i32)> =
        core.svcs.borrow().values().filter(|s| s.spec.runtime == RuntimeKind::Docker).filter_map(|s| Some((s.spec.id.clone(), s.obs.pid.filter(|p| *p > 0)?))).collect();
    let mut m = std::collections::HashMap::new();
    for (id, pid) in pids {
        match crate::runtime::cgroup::sample(pid as i64) {
            Ok(s) => {
                m.insert(id, s);
            }
            Err(e) => log!(DEBUG, "docker", "{id}: cgroup: {e}"),
        }
    }
    m
}
