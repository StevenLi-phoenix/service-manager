//! Collection and the push loop (architecture §4).
//!
//! - The collector produces one frame per interval (node + per-service + controller series).
//! - The pusher seals a batch per frame (frames + pending events + snapshot), appends it to the
//!   spool, then sends unacked batches oldest first. Events with severity ≥ warning seal and
//!   send a batch immediately. Failures back off exponentially (1 s → 60 s).
//! - Hello on start and after every network failure; columns are sent with the first frame of
//!   each schema after hello, and again for every hash the hub lists in `need_schema` (the hub
//!   then does not ack the batch; resending is idempotent: frames dedupe on (node, ts), events
//!   on id).
//! - A protocol mismatch (hello → 409, accepted=false) is fatal until upgrade: logged, retried
//!   every 10 min.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

use super::core::Core;
use super::hubclient::{Backoff, HubClient, HubError};
use super::spool::Spool;
use crate::collect::{Capability, FrameBuilder, Kind, Rates};
use crate::log;
use crate::model::event::{Event, Severity};
use crate::model::proto::{Hello, HelloResp, PROTOCOL_VERSION, Platform, Push, PushResp, WireFrame};
use crate::model::spec::{NodeSpec, RuntimeKind, ServiceSpec};
use crate::util::{DEBUG, ERROR, INFO, WARN, now_ms};

// ---------------------------------------------------------------- collector

/// A cumulative counter as a per-second rate scaled by `scale` (e.g. CPU µs → cores).
fn rate(b: &mut FrameBuilder<'_>, name: &str, labels: &[(&str, &str)], unit: &'static str, raw: Option<u64>, epoch: u64, scale: f64) {
    let mut key = name.to_string();
    for (a, v) in labels {
        key.push_str(&format!("|{a}={v}"));
    }
    let ts = b.frame.ts_ms;
    let v = match raw {
        Some(r) => b.rates.rate(&key, ts, r, epoch) * scale,
        None => f64::NAN,
    };
    b.push(name, labels, unit, Kind::Rate, v);
}

fn opt(v: Option<u64>) -> f64 {
    v.map(|x| x as f64).unwrap_or(f64::NAN)
}

/// Per-service series (architecture §6.3). Columns are stable per service; a stopped service
/// reports NaN, not 0.
fn service_series(core: &Core, b: &mut FrameBuilder<'_>) {
    let svcs: Vec<(String, RuntimeKind, Option<i32>, u64, Option<i64>)> =
        core.svcs.borrow().values().map(|s| (s.spec.id.clone(), s.spec.runtime, s.obs.pid.filter(|p| *p > 0), s.obs.pid_start, s.obs.started_at_ms)).collect();
    #[cfg(target_os = "linux")]
    let cg = super::rt_docker::usage(core);
    let now = b.frame.ts_ms;
    for (id, rt, pid, epoch, started) in svcs {
        let l: &[(&str, &str)] = &[("service", id.as_str())];
        let uptime = match (pid, started) {
            (Some(_), Some(s)) => ((now - s).max(0) as f64) / 1000.0,
            _ => f64::NAN,
        };
        match rt {
            RuntimeKind::Launchd => {
                #[cfg(target_os = "macos")]
                let u = pid.and_then(super::procs::tree_usage);
                #[cfg(not(target_os = "macos"))]
                let u: Option<(super::procs::Usage, usize)> = None;
                rate(b, "service.cpu.utilization", l, "ratio", u.map(|x| x.0.cpu_ns / 1000), epoch, 1e-6);
                b.gauge("service.memory.bytes", l, "bytes", opt(u.map(|x| x.0.mem)));
                rate(b, "service.disk.read_bytes_rate", l, "bytes/s", u.map(|x| x.0.disk_read), epoch, 1.0);
                rate(b, "service.disk.write_bytes_rate", l, "bytes/s", u.map(|x| x.0.disk_write), epoch, 1.0);
                b.gauge("service.processes", l, "1", opt(u.map(|x| x.1 as u64)));
            }
            RuntimeKind::Docker => {
                #[cfg(target_os = "linux")]
                let s = cg.get(&id);
                #[cfg(not(target_os = "linux"))]
                let s: Option<&crate::runtime::cgroup::Sample> = None;
                rate(b, "service.cpu.utilization", l, "ratio", s.map(|x| x.cpu_usage_usec), epoch, 1e-6);
                b.gauge("service.memory.bytes", l, "bytes", opt(s.map(|x| x.memory_used)));
                rate(b, "service.disk.read_bytes_rate", l, "bytes/s", s.map(|x| x.io_rbytes), epoch, 1.0);
                rate(b, "service.disk.write_bytes_rate", l, "bytes/s", s.map(|x| x.io_wbytes), epoch, 1.0);
                rate(b, "service.net.rx_bytes_rate", l, "bytes/s", s.and_then(|x| x.net_rx_bytes), epoch, 1.0);
                rate(b, "service.net.tx_bytes_rate", l, "bytes/s", s.and_then(|x| x.net_tx_bytes), epoch, 1.0);
                b.gauge("service.processes", l, "1", opt(s.and_then(|x| x.pids_current)));
            }
        }
        b.gauge("service.uptime_seconds", l, "s", uptime);
    }
}

pub async fn collect_loop(core: Rc<Core>, tx: UnboundedSender<WireFrame>, extra_caps: Vec<Capability>) {
    let mut c = crate::collect::node_collector();
    core.boot_time.set(c.boot_time());
    let mut rates = Rates::default();
    let mut iv = tokio::time::interval(Duration::from_secs(core.cfg.collect_interval_s));
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        iv.tick().await;
        let t0 = std::time::Instant::now();
        let epoch = c.boot_time();
        let mut b = FrameBuilder::new(now_ms(), &mut rates, epoch);
        c.collect(&mut b);
        service_series(&core, &mut b);
        // Source gauges: cert days left, queue ages, log line counters, Caddy/Prometheus values.
        let mut gauges = core.sources.borrow().gauges();
        // Stable column order keeps the schema hash stable between ticks.
        gauges.sort_by(|a, b| (&a.name, &a.labels).cmp(&(&b.name, &b.labels)));
        for g in &gauges {
            let labels: Vec<(&str, &str)> = g.labels.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            if g.cumulative {
                // Counters (log.lines, caddy.requests, …) travel as rates under the same name.
                let raw = (g.value.is_finite() && g.value >= 0.0).then_some(g.value as u64);
                b.counter(&g.name, &labels, "1/s", raw);
            } else {
                b.gauge(&g.name, &labels, "1", g.value);
            }
        }
        b.gauge("controller.spool_bytes", &[], "bytes", core.spool_bytes.get() as f64);
        let f = b.finish();
        if f.dropped > 0 {
            log!(WARN, "collect", "{} series over the {} cap dropped", f.dropped, crate::collect::MAX_SERIES);
        }
        let mut caps = c.capabilities();
        caps.extend(extra_caps.iter().cloned());
        *core.caps.borrow_mut() = caps;
        let wf = WireFrame {
            ts_ms: f.ts_ms,
            schema_hash: f.schema_hash(),
            values: f.values.iter().map(|v| if v.is_finite() { Some(*v as f32) } else { None }).collect(),
            columns: Some(f.columns),
        };
        log!(DEBUG, "collect", "frame: {} series in {} us", wf.values.len(), t0.elapsed().as_micros());
        if tx.send(wf).is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------- hello

pub fn platform() -> Platform {
    #[cfg(target_os = "macos")]
    let os_version = {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        let name = c"kern.osproductversion";
        let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
        if rc == 0 { String::from_utf8_lossy(&buf[..len.saturating_sub(1)]).into_owned() } else { "unknown".into() }
    };
    #[cfg(target_os = "linux")]
    let os_version = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "unknown".into());
    Platform { os: std::env::consts::OS.into(), os_version, arch: std::env::consts::ARCH.into() }
}

fn hello_body(core: &Core) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        node: core.cfg.node.clone(),
        controller_version: env!("CARGO_PKG_VERSION").into(),
        platform: platform(),
        capabilities: core.caps.borrow().clone(),
        boot_time: core.boot_time.get(),
        clock_ms: now_ms(),
    }
}

// ---------------------------------------------------------------- spec resync

/// Local view of the node's declaration revision (max over cached declarations, or the last
/// revision we fully resynced to).
fn local_revision(core: &Core) -> i64 {
    let svc = core.svcs.borrow().values().map(|s| s.revision).max().unwrap_or(0);
    let node = core.node_spec.borrow().as_ref().map(|n| n.1).unwrap_or(0);
    let synced = std::fs::read_to_string(core.cfg.state_dir.join("spec_revision")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    svc.max(node).max(synced)
}

/// `GET /v1/specs?node=<node>`: apply what is newer than the cache, remove what the hub
/// deleted. Declarations the hub does not mention are left alone.
async fn resync(core: Rc<Core>, hub: HubClient, target: i64) {
    let path = format!("/v1/specs?node={}", crate::runtime::docker::qenc(&core.cfg.node));
    let v: Value = match hub.get(&path, Duration::from_secs(20)).await {
        Ok(v) => v,
        Err(e) => {
            log!(WARN, "resync", "{path}: {e}");
            return;
        }
    };
    let rows = v["specs"].as_array().cloned().unwrap_or_default();
    let mut ok = true;
    for r in rows {
        let kind = r["kind"].as_str().unwrap_or("");
        let rev = r["revision"].as_i64().unwrap_or(0);
        let deleted = r["deleted"].as_bool().unwrap_or(false);
        match kind {
            "service" => {
                let id = r["id"].as_str().unwrap_or("").to_string();
                let cached = core.svcs.borrow().get(&id).map(|s| s.revision);
                if deleted {
                    if cached.is_some_and(|c| c < rev) {
                        log!(INFO, "resync", "{id}: deleted at revision {rev}; removing");
                        if let Err(e) = super::ops::remove(&core, &id).await {
                            log!(WARN, "resync", "{id}: remove: {}", e.msg);
                            ok = false;
                        }
                    }
                    continue;
                }
                if cached.is_some_and(|c| c >= rev) {
                    continue;
                }
                match serde_json::from_value::<ServiceSpec>(r["spec"].clone()) {
                    Ok(spec) => {
                        log!(INFO, "resync", "{id}: applying revision {rev} (cached {cached:?})");
                        if let Err(e) = super::ops::apply(&core, spec, rev).await {
                            log!(WARN, "resync", "{id}: apply: {}", e.msg);
                            ok = false;
                        }
                    }
                    Err(e) => {
                        log!(WARN, "resync", "{id}: undecodable declaration: {e}");
                        ok = false;
                    }
                }
            }
            "node" if !deleted => {
                let cached = core.node_spec.borrow().as_ref().map(|n| n.1);
                if cached.is_some_and(|c| c >= rev) {
                    continue;
                }
                match serde_json::from_value::<NodeSpec>(r["spec"].clone()) {
                    Ok(spec) if spec.node == core.cfg.node => {
                        let c = super::core::CachedNode { spec: spec.clone(), revision: rev };
                        let _ = super::fsutil::write_atomic(&core.cfg.state_dir.join("node.json"), &serde_json::to_vec_pretty(&c).unwrap_or_default(), 0o600);
                        core.sources.borrow_mut().apply_node(&spec);
                        *core.node_spec.borrow_mut() = Some((spec, rev));
                    }
                    _ => ok = false,
                }
            }
            _ => {}
        }
    }
    if ok {
        let _ = super::fsutil::write_atomic(&core.cfg.state_dir.join("spec_revision"), target.to_string().as_bytes(), 0o600);
        log!(INFO, "resync", "declarations at revision {target}");
    }
}

// ---------------------------------------------------------------- pusher

pub struct Pusher {
    core: Rc<Core>,
    hub: HubClient,
    spool: Spool,
    hello_ok: bool,
    sent_schemas: HashSet<u64>,
    backoff: Backoff,
    retry_at: Option<Instant>,
    last_sealed: u64,
    attempted: HashSet<u64>,
    /// Consecutive non-auth 4xx answers for the same batch.
    rejects: (u64, u32),
    frames: Vec<WireFrame>,
    events: Vec<Event>,
}

const BATCHES_PER_FLUSH: usize = 50;

impl Pusher {
    pub fn new(core: Rc<Core>, hub: HubClient, spool: Spool) -> Pusher {
        core.spool_bytes.set(spool.bytes());
        Pusher {
            core,
            hub,
            spool,
            hello_ok: false,
            sent_schemas: HashSet::new(),
            backoff: Backoff::new(Duration::from_secs(60)),
            retry_at: Some(Instant::now()),
            last_sealed: 0,
            attempted: HashSet::new(),
            rejects: (0, 0),
            frames: vec![],
            events: vec![],
        }
    }

    fn take_event(&mut self, mut e: Event) -> bool {
        if e.node.is_none() {
            e.node = Some(self.core.cfg.node.clone());
        }
        let urgent = e.severity >= Severity::Warning;
        self.events.push(e);
        urgent
    }

    fn seal(&mut self) {
        if self.frames.is_empty() && self.events.is_empty() {
            return;
        }
        let mut p = Push {
            node: self.core.cfg.node.clone(),
            batch: 0,
            frames: std::mem::take(&mut self.frames),
            events: std::mem::take(&mut self.events),
            snapshot: Some(self.core.snapshot()),
            replay: false,
        };
        match self.spool.append(&mut p) {
            Ok((b, gap)) => {
                self.last_sealed = b;
                log!(DEBUG, "push", "sealed batch {b}: {} frames, {} events", p.frames.len(), p.events.len());
                if let Some(g) = gap {
                    let ev = Event::new("data.gap", &self.core.source("spool"), Severity::Warning).node(&self.core.cfg.node).data(json!({
                        "reason": "spool over its size limit",
                        "limit_bytes": self.core.cfg.spool_max_bytes,
                        "dropped_frames": g.dropped_frames,
                        "dropped_events": g.dropped_events,
                        "dropped_batches": g.dropped_batches,
                        "from": g.from_ms.map(crate::util::rfc3339),
                        "to": g.to_ms.map(crate::util::rfc3339),
                    }));
                    self.events.push(ev);
                }
            }
            Err(e) => {
                // Without a spool the batch is lost; keep the events for the next attempt.
                log!(ERROR, "push", "spool append failed: {e}");
                self.events = p.events;
            }
        }
        self.core.spool_bytes.set(self.spool.bytes());
    }

    async fn hello(&mut self) -> bool {
        // Sample clock_ms after the connection is up: the hub compares it with arrival time, and
        // connect retransmits on a lossy link otherwise read as clock skew.
        let mut h = hello_body(&self.core);
        match self.hub.post_after_connect::<Hello, HelloResp, _>("/v1/controller/hello", move || {
            h.clock_ms = now_ms();
            h
        }, Duration::from_secs(15)).await {
            Ok(r) if r.accepted => {
                self.hello_ok = true;
                self.sent_schemas.clear();
                self.backoff.reset();
                let skew = r.hub_time_ms - now_ms();
                log!(INFO, "push", "hello accepted; hub clock {skew:+} ms, spec revision {}, {} batches spooled", r.spec_revision, self.spool.pending());
                let local = local_revision(&self.core);
                if r.spec_revision != local {
                    log!(INFO, "push", "spec revision {} differs from cached {local}; resyncing", r.spec_revision);
                    tokio::task::spawn_local(resync(self.core.clone(), self.hub.clone(), r.spec_revision));
                }
                true
            }
            Ok(r) => {
                self.fatal(r.reason.unwrap_or_default());
                false
            }
            Err(HubError::Status(409, body)) => {
                let reason = serde_json::from_str::<HelloResp>(&body).ok().and_then(|r| r.reason).unwrap_or(body);
                self.fatal(reason);
                false
            }
            Err(e) => {
                self.fail(&e);
                false
            }
        }
    }

    fn fatal(&mut self, reason: String) {
        log!(ERROR, "push", "hub refused this controller (protocol {PROTOCOL_VERSION}): {reason}; upgrade needed, retrying in 10 min");
        self.retry_at = Some(Instant::now() + Duration::from_secs(600));
    }

    fn fail(&mut self, e: &HubError) {
        let d = match e {
            HubError::Status(401 | 403, _) => Duration::from_secs(60),
            _ => self.backoff.next_delay(),
        };
        if matches!(e, HubError::Network(_) | HubError::Status(401 | 403 | 409, _)) {
            self.hello_ok = false;
        }
        log!(WARN, "push", "{e}; {} batches spooled ({} bytes), retrying in {} s", self.spool.pending(), self.spool.bytes(), d.as_secs());
        self.retry_at = Some(Instant::now() + d);
    }

    /// Sends spooled batches oldest first (at most BATCHES_PER_FLUSH per call).
    async fn flush(&mut self) {
        if self.retry_at.is_some_and(|t| t > Instant::now()) {
            return;
        }
        self.retry_at = None;
        if !self.hello_ok && !self.hello().await {
            return;
        }
        for _ in 0..BATCHES_PER_FLUSH {
            let mut p = match self.spool.peek() {
                Ok(Some(p)) => p,
                Ok(None) => return,
                Err(e) => {
                    log!(ERROR, "push", "spool read failed: {e}");
                    self.retry_at = Some(Instant::now() + Duration::from_secs(10));
                    return;
                }
            };
            let live = p.batch == self.last_sealed && !self.attempted.contains(&p.batch);
            p.replay = !live;
            if !live {
                p.snapshot = None; // stale; the next live batch carries a fresh one
            }
            for f in &mut p.frames {
                if !self.sent_schemas.contains(&f.schema_hash) {
                    f.columns = self.spool.schema(f.schema_hash).cloned();
                }
            }
            let batch = p.batch;
            match self.hub.post::<_, PushResp>("/v1/controller/push", &p, Duration::from_secs(20)).await {
                Ok(r) => {
                    self.backoff.reset();
                    for f in &p.frames {
                        if f.columns.is_some() {
                            self.sent_schemas.insert(f.schema_hash);
                        }
                    }
                    for h in &r.need_schema {
                        self.sent_schemas.remove(h);
                    }
                    if r.acked_batch >= batch {
                        self.attempted.remove(&batch);
                        if let Err(e) = self.spool.ack(batch) {
                            log!(ERROR, "push", "spool ack failed: {e}");
                        }
                        self.core.spool_bytes.set(self.spool.bytes());
                        log!(DEBUG, "push", "batch {batch} acked{}", if p.replay { " (replay)" } else { "" });
                    } else if !r.need_schema.is_empty() {
                        // Not acked because the hub lacks a schema: resend with columns.
                        let missing: Vec<u64> = r.need_schema.iter().filter(|h| self.spool.schema(**h).is_none()).copied().collect();
                        log!(INFO, "push", "batch {batch}: hub needs schemas {:?}; resending with columns", r.need_schema);
                        if !missing.is_empty() {
                            // Schema lost locally (pruned): the frames cannot be described; drop them.
                            log!(WARN, "push", "batch {batch}: schemas {missing:?} unknown locally; acking to move on");
                            let _ = self.spool.ack(batch);
                        }
                        self.attempted.insert(batch);
                    } else {
                        log!(WARN, "push", "batch {batch}: hub acked {} only", r.acked_batch);
                        self.attempted.insert(batch);
                        self.retry_at = Some(Instant::now() + self.backoff.next_delay());
                        return;
                    }
                }
                Err(HubError::Status(code @ (400 | 413 | 422), msg)) => {
                    self.attempted.insert(batch);
                    self.rejects = if self.rejects.0 == batch { (batch, self.rejects.1 + 1) } else { (batch, 1) };
                    if self.rejects.1 >= 3 {
                        log!(ERROR, "push", "batch {batch}: rejected {} times ({code}: {msg}); dropping it", self.rejects.1);
                        let _ = self.spool.ack(batch);
                        let ev = Event::new("data.gap", &self.core.source("spool"), Severity::Warning)
                            .node(&self.core.cfg.node)
                            .data(json!({"reason": "batch rejected by the hub", "batch": batch, "status": code, "dropped_frames": p.frames.len(), "dropped_events": p.events.len()}));
                        self.events.push(ev);
                        continue;
                    }
                    self.fail(&HubError::Status(code, msg));
                    return;
                }
                Err(e) => {
                    self.attempted.insert(batch);
                    self.fail(&e);
                    return;
                }
            }
        }
        // More to send: continue on the next loop turn without waiting.
        self.retry_at = Some(Instant::now());
    }

    pub async fn run(mut self, mut frames: UnboundedReceiver<WireFrame>, mut events: UnboundedReceiver<Event>, shutdown: Rc<tokio::sync::Notify>) {
        loop {
            let far = Instant::now() + Duration::from_secs(3600);
            let wake = self.retry_at.unwrap_or(far);
            let mut seal = false;
            let mut urgent = false;
            tokio::select! {
                f = frames.recv() => match f {
                    Some(f) => {
                        self.frames.push(f);
                        seal = true;
                    }
                    None => return,
                },
                e = events.recv() => match e {
                    Some(e) => {
                        urgent |= self.take_event(e);
                        while let Ok(e) = events.try_recv() {
                            urgent |= self.take_event(e);
                        }
                    }
                    None => return,
                },
                _ = tokio::time::sleep_until(wake), if self.retry_at.is_some() => {}
                _ = shutdown.notified() => {
                    while let Ok(e) = events.try_recv() {
                        self.take_event(e);
                    }
                    self.seal();
                    self.retry_at = None;
                    let _ = tokio::time::timeout(Duration::from_secs(3), self.flush()).await;
                    log!(INFO, "push", "stopped; {} batches left in the spool", self.spool.pending());
                    return;
                }
            }
            if seal || urgent {
                self.seal();
                if !self.events.is_empty() && self.events.iter().any(|e| e.severity >= Severity::Warning) {
                    self.seal(); // a data.gap produced by this seal
                }
            }
            self.flush().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_is_filled() {
        let p = platform();
        assert!(!p.os.is_empty() && !p.arch.is_empty());
        assert_ne!(p.os_version, "unknown");
    }
}
