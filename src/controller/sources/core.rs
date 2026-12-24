//! Source plumbing: per-source status (ok/failing) with `source.unavailable`/`recovered` events on
//! transitions, gauges, and the periodic runner that gives every source its own task, a per-run
//! timeout and backoff after failures (architecture §8.1).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Emit;
use crate::model::event::{Event, Severity};
use crate::model::proto::SourceStatus;
use crate::util::{DEBUG, INFO, WARN, now_ms};

/// One sampled value a source exposes (cert days left, queue age, log line counters, Caddy and
/// Prometheus series). Counters are cumulative since the source started.
#[derive(Debug, Clone, PartialEq)]
pub struct Gauge {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub value: f64,
    /// Cumulative count since the source started: controller-core pushes it with
    /// `FrameBuilder::counter`, so the frame carries a per-second rate under the same name.
    pub cumulative: bool,
}

impl Gauge {
    pub fn new(name: &str, labels: &[(&str, &str)], value: f64) -> Gauge {
        Gauge {
            name: name.into(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            value,
            cumulative: false,
        }
    }
    pub fn counter(name: &str, labels: &[(&str, &str)], value: f64) -> Gauge {
        Gauge { cumulative: true, ..Gauge::new(name, labels, value) }
    }
}

/// Locks ignoring poisoning (release builds abort on panic, so poison only happens in tests).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A reported failure whose closing event (`health.recovered` / `source.recovered`) is still due.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OpenFailure {
    /// `health.recovered` or `source.recovered`.
    closes_with: String,
    /// `Ctx::id` and `Ctx::kind` of the source.
    source: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service: Option<String>,
}

/// The failures the hub was told about and not yet told are over. The hub keeps an alert open (and
/// ignores further failures of the same check) until it gets the closing event, so this outlives
/// the check's task and, in `path`, the controller.
#[derive(Default)]
struct OpenFailures {
    path: Option<PathBuf>,
    list: Vec<OpenFailure>,
}

impl OpenFailures {
    fn save(&self) {
        let Some(p) = &self.path else { return };
        if let Err(e) = serde_json::to_vec(&self.list).map_err(std::io::Error::other).and_then(|b| crate::controller::fsutil::write_atomic(p, &b, 0o600)) {
            crate::log!(WARN, "sources", "saving {}: {e}", p.display());
        }
    }
}

#[derive(Default)]
pub struct Shared {
    pub statuses: Mutex<BTreeMap<String, SourceStatus>>,
    pub gauges: Mutex<BTreeMap<String, Vec<Gauge>>>,
    open: Mutex<OpenFailures>,
}

impl Shared {
    /// Keeps the open failures in `path` and loads what the previous controller left there.
    pub fn load_open(&self, path: PathBuf) {
        let mut o = lock(&self.open);
        if let Ok(raw) = std::fs::read(&path) {
            match serde_json::from_slice(&raw) {
                Ok(l) => o.list = l,
                Err(e) => crate::log!(WARN, "sources", "{}: {e}; ignoring", path.display()),
            }
        }
        if !o.list.is_empty() {
            crate::log!(INFO, "sources", "failures still open from before: {}", o.list.iter().map(|f| f.source.as_str()).collect::<Vec<_>>().join(", "));
        }
        o.path = Some(path);
    }

    /// Takes out the closing events due for sources that match `gone`: nothing checks them any more,
    /// so nothing else would send them.
    pub fn close_removed(&self, node: &str, gone: impl Fn(&str) -> bool) -> Vec<Event> {
        let mut o = lock(&self.open);
        let (due, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut o.list).into_iter().partition(|f| gone(&f.source));
        o.list = keep;
        if !due.is_empty() {
            o.save();
        }
        due.into_iter()
            .map(|f| {
                crate::log!(INFO, "sources", "{}: no longer checked; closing its open failure with {}", f.source, f.closes_with);
                let ev = Event::new(&f.closes_with, &format!("/service-manager/{node}/{}", f.kind), Severity::Info)
                    .node(node)
                    .data(json!({ "source": f.source, "kind": f.kind, "reason": "no longer checked" }));
                match &f.service {
                    Some(s) => ev.service(s),
                    None => ev,
                }
            })
            .collect()
    }

    pub fn forget(&self, id: &str) {
        lock(&self.statuses).remove(id);
        lock(&self.gauges).remove(id);
    }
}

/// What a source task gets: who it is, where events go, where its status lives.
#[derive(Clone)]
pub struct Ctx {
    pub node: Arc<str>,
    pub emit: Emit,
    pub shared: Arc<Shared>,
    /// Source id, e.g. `health:asr:0`, `log:asr`, or a NodeSpec source id.
    pub id: String,
    /// Kind for status and the event `source` path (`/service-manager/<node>/<kind>`).
    pub kind: String,
}

impl Ctx {
    pub fn new(node: Arc<str>, emit: Emit, shared: Arc<Shared>, id: &str, kind: &str) -> Ctx {
        let c = Ctx { node, emit, shared, id: id.into(), kind: kind.into() };
        lock(&c.shared.statuses).entry(c.id.clone()).or_insert_with(|| SourceStatus {
            id: c.id.clone(),
            kind: c.kind.clone(),
            state: "ok".into(),
            last_ok_ms: None,
            last_error: None,
        });
        c
    }

    /// A new event from this source, node set.
    pub fn event(&self, ty: &str, sev: Severity) -> Event {
        Event::new(ty, &format!("/service-manager/{}/{}", self.node, self.kind), sev).node(&self.node)
    }

    /// Remembers that a failure was reported which `closes_with` has to follow.
    pub fn failure_opened(&self, closes_with: &str, service: Option<&str>) {
        let mut o = lock(&self.shared.open);
        if o.list.iter().any(|f| f.source == self.id && f.closes_with == closes_with) {
            return;
        }
        o.list.push(OpenFailure { closes_with: closes_with.into(), source: self.id.clone(), kind: self.kind.clone(), service: service.map(Into::into) });
        o.save();
    }

    /// Whether `closes_with` is due, possibly since an earlier controller run; it no longer is after this.
    pub fn failure_closed(&self, closes_with: &str) -> bool {
        let mut o = lock(&self.shared.open);
        let n = o.list.len();
        o.list.retain(|f| f.source != self.id || f.closes_with != closes_with);
        let closed = o.list.len() < n;
        if closed {
            o.save();
        }
        closed
    }

    pub fn send(&self, ev: Event) {
        crate::log!(INFO, "sources", "{}: event {} ({:?})", self.id, ev.ty, ev.severity);
        if self.emit.send(ev).is_err() {
            crate::log!(DEBUG, "sources", "{}: event channel closed", self.id);
        }
    }

    pub fn ok(&self) {
        {
            let mut st = lock(&self.shared.statuses);
            let Some(s) = st.get_mut(&self.id) else { return };
            s.state = "ok".into();
            s.last_ok_ms = Some(now_ms());
        }
        if self.failure_closed("source.recovered") {
            crate::log!(INFO, "sources", "{}: recovered", self.id);
            self.send(self.event("source.recovered", Severity::Info).data(json!({ "source": self.id, "kind": self.kind })));
        }
    }

    /// Marks the source failing (its own fault: DNS, missing binary, timeout, parse error).
    pub fn fail(&self, err: &str) {
        let err = super::text::clip(err, 300);
        let first = {
            let mut st = lock(&self.shared.statuses);
            let Some(s) = st.get_mut(&self.id) else { return };
            let first = s.state != "failing";
            s.state = "failing".into();
            s.last_error = Some(err.clone());
            first
        };
        if first {
            crate::log!(WARN, "sources", "{}: failing: {err}", self.id);
            self.failure_opened("source.recovered", None);
            self.send(self.event("source.unavailable", Severity::Warning).data(json!({
                "source": self.id, "kind": self.kind, "error": err,
            })));
        } else {
            crate::log!(DEBUG, "sources", "{}: still failing: {err}", self.id);
        }
    }

    pub fn set_gauges(&self, g: Vec<Gauge>) {
        lock(&self.shared.gauges).insert(self.id.clone(), g);
    }
}

/// A source polled on an interval. `tick` errors mark the source failing; they never stop it.
pub trait Tick: Send + 'static {
    fn tick(&mut self, ctx: &Ctx) -> impl Future<Output = Result<(), String>> + Send;
}

/// Next delay after `fails` consecutive failed runs: the interval, doubling up to 10 minutes
/// (never shorter than the interval).
pub fn backoff(interval: Duration, fails: u32) -> Duration {
    if fails == 0 {
        return interval;
    }
    let cap = Duration::from_secs(600).max(interval);
    interval.saturating_mul(1u32 << fails.min(10)).min(cap)
}

/// Runs `t.tick` every `interval`, each run bounded by `timeout`.
pub async fn run_periodic<T: Tick>(ctx: Ctx, mut t: T, interval: Duration, timeout: Duration) {
    let mut fails = 0u32;
    loop {
        let start = Instant::now();
        let res = tokio::time::timeout(timeout, t.tick(&ctx)).await;
        let took = start.elapsed();
        crate::log!(DEBUG, "sources", "{}: run took {} ms", ctx.id, took.as_millis());
        match res {
            Ok(Ok(())) => {
                fails = 0;
                ctx.ok();
            }
            Ok(Err(e)) => {
                fails = fails.saturating_add(1);
                ctx.fail(&e);
            }
            Err(_) => {
                fails = fails.saturating_add(1);
                ctx.fail(&format!("run timed out after {} s", timeout.as_secs_f64()));
            }
        }
        tokio::time::sleep(backoff(interval, fails)).await;
    }
}

/// Spawns on the controller's runtime; None (logged) outside one.
pub fn spawn<F>(rt: &Option<tokio::runtime::Handle>, what: &str, fut: F) -> Option<tokio::task::AbortHandle>
where
    F: Future<Output = ()> + Send + 'static,
{
    match rt {
        Some(h) => Some(h.spawn(fut).abort_handle()),
        None => {
            crate::log!(crate::util::ERROR, "sources", "{what}: no tokio runtime; source not started");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let s = Duration::from_secs;
        assert_eq!(backoff(s(30), 0), s(30));
        assert_eq!(backoff(s(30), 1), s(60));
        assert_eq!(backoff(s(30), 5), s(600));
        assert_eq!(backoff(s(3600), 3), s(3600));
        assert_eq!(backoff(s(30), 40), s(600));
    }

    #[test]
    fn status_transitions_emit_once() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("n".into(), tx, Arc::default(), "x", "cert");
        ctx.fail("boom");
        ctx.fail("boom again");
        ctx.ok();
        ctx.ok();
        let types: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.ty).collect();
        assert_eq!(types, ["source.unavailable", "source.recovered"]);
        let st = lock(&ctx.shared.statuses);
        assert_eq!(st["x"].state, "ok");
        assert_eq!(st["x"].last_error.as_deref(), Some("boom again"));
    }
}
