//! Health checks (architecture §8.2): `http` (status range), `tcp` (connect), `command` (exit 0).
//!
//! State machine per check: unknown → starting (grace) → healthy ⇄ unhealthy. Failures inside
//! `start_grace_s` (from apply or `service_started`) are not counted. `health.failed` is emitted
//! when consecutive failures reach `failure_threshold`, `health.recovered` when consecutive
//! successes reach `recovery_threshold` after a reported failure -- never once per probe, and
//! never a restart. A probe that cannot run (bad URL, DNS failure, missing command) is a fault of
//! the source (`source.unavailable`), not of the service.
//!
//! AMS parity: AMS's supervisor probe and `ams.ops.gate.HealthGate` ("3 consecutive failures") map
//! to `failure_threshold` (default 3); AMS `start_period_s` maps to `start_grace_s`; the AMS
//! watcher's 2xx/3xx + `health_accept` maps to `expect` (default `200-399`). Re-reporting every
//! 30 min while down is left to the hub's alert `repeat_interval`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::core::{Ctx, lock};
use super::exec::{CmdErr, HttpErr, http_get, run_cmd};
use crate::model::event::{Severity, sanitize_untrusted};
use crate::model::spec::HealthCheck;
use crate::util::{DEBUG, INFO, now_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Unknown,
    Starting,
    Healthy,
    Unhealthy,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Unknown => "unknown",
            State::Starting => "starting",
            State::Healthy => "healthy",
            State::Unhealthy => "unhealthy",
        }
    }
}

/// Result of one probe.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ok(String),
    /// The target is unhealthy; `detail` is ours, `output` is the target's (untrusted).
    Fail { detail: String, output: Option<String> },
    /// The probe could not run; does not count either way.
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Failed,
    Recovered,
}

/// Pure state machine; time is injected (ms).
#[derive(Debug, Clone)]
pub struct Machine {
    pub failure_threshold: u32,
    pub recovery_threshold: u32,
    pub grace_ms: i64,
    pub state: State,
    fails: u32,
    succs: u32,
    grace_until: i64,
    /// A `health.failed` was emitted and not yet followed by `health.recovered`.
    reported_failed: bool,
    unhealthy_since: Option<i64>,
    pub last_detail: String,
}

impl Machine {
    pub fn new(failure_threshold: u32, recovery_threshold: u32, grace_s: u32, now: i64) -> Machine {
        let mut m = Machine {
            failure_threshold: failure_threshold.max(1),
            recovery_threshold: recovery_threshold.max(1),
            grace_ms: grace_s as i64 * 1000,
            state: State::Unknown,
            fails: 0,
            succs: 0,
            grace_until: 0,
            reported_failed: false,
            unhealthy_since: None,
            last_detail: String::new(),
        };
        m.restart_grace(now);
        m
    }

    /// (Re)start of the service: a new grace period, counters cleared.
    pub fn restart_grace(&mut self, now: i64) {
        self.grace_until = now + self.grace_ms;
        self.state = if self.grace_ms > 0 { State::Starting } else { State::Unknown };
        self.fails = 0;
        self.succs = 0;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.fails
    }

    pub fn observe(&mut self, o: &Outcome, now: i64) -> Option<Transition> {
        match o {
            Outcome::Error(_) => None,
            Outcome::Ok(d) => {
                self.last_detail = d.clone();
                self.fails = 0;
                self.succs = self.succs.saturating_add(1);
                let healthy_now = match self.state {
                    State::Healthy => false,
                    State::Unknown | State::Starting => true,
                    State::Unhealthy => self.succs >= self.recovery_threshold,
                };
                if !healthy_now {
                    return None;
                }
                self.state = State::Healthy;
                if self.reported_failed {
                    self.reported_failed = false;
                    return Some(Transition::Recovered);
                }
                None
            }
            Outcome::Fail { detail, .. } => {
                self.last_detail = detail.clone();
                self.succs = 0;
                if now < self.grace_until {
                    return None;
                }
                self.fails = self.fails.saturating_add(1);
                if self.state == State::Unhealthy || self.fails < self.failure_threshold {
                    return None;
                }
                self.state = State::Unhealthy;
                self.unhealthy_since = Some(now);
                if self.reported_failed {
                    return None;
                }
                self.reported_failed = true;
                Some(Transition::Failed)
            }
        }
    }

    pub fn unhealthy_for_ms(&self, now: i64) -> Option<i64> {
        self.unhealthy_since.map(|t| now - t)
    }
}

/// Accepted HTTP status ranges, e.g. `200-399` or `200,204,300-302`.
pub fn parse_expect(s: &str) -> Result<Vec<(u16, u16)>, String> {
    let mut out = vec![];
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let a: u16 = a.trim().parse().map_err(|_| format!("bad expect {s:?}"))?;
        let b: u16 = b.trim().parse().map_err(|_| format!("bad expect {s:?}"))?;
        if a > b || a < 100 || b > 599 {
            return Err(format!("bad expect {s:?}"));
        }
        out.push((a, b));
    }
    if out.is_empty() {
        return Err(format!("bad expect {s:?}"));
    }
    Ok(out)
}

/// What a probe needs, decoupled from the spec so tests can use millisecond timings.
#[derive(Debug, Clone)]
pub struct Probe {
    pub kind: String,
    pub target: Option<String>,
    pub argv: Vec<String>,
    pub expect: String,
    pub timeout: Duration,
}

impl Probe {
    pub fn from_spec(h: &HealthCheck) -> Probe {
        Probe {
            kind: h.kind.clone(),
            target: h.target.clone(),
            argv: h.argv.clone(),
            expect: h.expect.clone(),
            timeout: Duration::from_secs(h.timeout_s.max(1) as u64),
        }
    }

    /// Short system description for events and logs (never contains target output).
    pub fn describe(&self) -> Value {
        match self.kind.as_str() {
            "command" => json!({ "kind": "command", "argv0": self.argv.first() }),
            k => json!({ "kind": k, "target": self.target }),
        }
    }

    pub async fn run(&self) -> Outcome {
        match self.kind.as_str() {
            "http" => self.http().await,
            "tcp" => self.tcp().await,
            "command" => self.command().await,
            k => Outcome::Error(format!("unknown health kind {k:?}")),
        }
    }

    async fn http(&self) -> Outcome {
        let Some(url) = &self.target else { return Outcome::Error("http check without target".into()) };
        let ranges = match parse_expect(&self.expect) {
            Ok(r) => r,
            Err(e) => return Outcome::Error(e),
        };
        match http_get(url, self.timeout, 0).await {
            Ok((code, _)) if ranges.iter().any(|(a, b)| (*a..=*b).contains(&code)) => Outcome::Ok(format!("HTTP {code}")),
            Ok((code, _)) => Outcome::Fail { detail: format!("HTTP {code} (expect {})", self.expect), output: None },
            Err(HttpErr::Setup(e)) => Outcome::Error(e),
            Err(HttpErr::Target(e)) => Outcome::Fail { detail: e, output: None },
        }
    }

    async fn tcp(&self) -> Outcome {
        let Some(t) = &self.target else { return Outcome::Error("tcp check without target".into()) };
        let fut = async {
            let addrs: Vec<_> = match tokio::net::lookup_host(t.as_str()).await {
                Ok(a) => a.collect(),
                Err(e) => return Outcome::Error(format!("resolve {t}: {e}")),
            };
            let mut last = format!("resolve {t}: no address");
            for a in addrs {
                match tokio::net::TcpStream::connect(a).await {
                    Ok(_) => return Outcome::Ok(format!("connect {a} ok")),
                    Err(e) => last = format!("connect {a}: {e}"),
                }
            }
            Outcome::Fail { detail: last, output: None }
        };
        tokio::time::timeout(self.timeout, fut)
            .await
            .unwrap_or_else(|_| Outcome::Fail { detail: format!("connect {t}: timed out"), output: None })
    }

    async fn command(&self) -> Outcome {
        match run_cmd(&self.argv, self.timeout, 16 * 1024).await {
            Ok(o) if o.ok() => Outcome::Ok("exit 0".into()),
            Ok(o) => Outcome::Fail {
                detail: match o.code {
                    Some(c) => format!("exit {c}"),
                    None => "killed by signal".into(),
                },
                output: Some(o.tail(4096)),
            },
            Err(CmdErr::Timeout) => Outcome::Fail { detail: format!("timed out after {} s", self.timeout.as_secs_f64()), output: None },
            Err(e) => Outcome::Error(e.to_string()),
        }
    }
}

/// A running check's shared state (read by `Sources::health`, reset by `service_started`).
pub type Shared = Arc<Mutex<Machine>>;

/// Everything the check task needs.
pub struct Check {
    pub ctx: Ctx,
    pub service: Option<String>,
    pub index: usize,
    pub probe: Probe,
    pub interval: Duration,
    pub machine: Shared,
}

fn links(svc: &str) -> Value {
    json!({
        "service": format!("/v1/services/{svc}"),
        "logs": format!("/v1/services/{svc}/logs?tail=200"),
        "health": "/v1/health",
    })
}

impl Check {
    /// Probe forever; the probe has its own timeout and an outer bound guards against hangs.
    pub async fn run(self) {
        let outer = self.probe.timeout + Duration::from_secs(2);
        loop {
            let t0 = std::time::Instant::now();
            let outcome = match tokio::time::timeout(outer, self.probe.run()).await {
                Ok(o) => o,
                Err(_) => Outcome::Fail { detail: "probe hung past its timeout".into(), output: None },
            };
            crate::log!(DEBUG, "health", "{}: {:?} in {} ms", self.ctx.id, outcome, t0.elapsed().as_millis());
            self.handle(outcome, now_ms());
            tokio::time::sleep(self.interval).await;
        }
    }

    pub fn handle(&self, outcome: Outcome, now: i64) {
        match &outcome {
            Outcome::Error(e) => self.ctx.fail(e),
            _ => self.ctx.ok(),
        }
        let (tr, before, after, fails, unhealthy_for) = {
            let mut m = lock(&self.machine);
            let before = m.state;
            let tr = m.observe(&outcome, now);
            (tr, before, m.state, m.consecutive_failures(), m.unhealthy_for_ms(now))
        };
        // The first success of a new check also ends a failure reported before the controller (or
        // the check, on a changed declaration) started over.
        let tr = match (tr, after) {
            (Some(Transition::Failed), _) => {
                self.ctx.failure_opened("health.recovered", self.service.as_deref());
                tr
            }
            (_, State::Healthy) if before != State::Healthy && self.ctx.failure_closed("health.recovered") => Some(Transition::Recovered),
            _ => tr,
        };
        if before != after {
            crate::log!(INFO, "health", "{}: {} -> {}", self.ctx.id, before.as_str(), after.as_str());
        }
        let Some(tr) = tr else { return };
        let mut data = json!({ "check": self.probe.describe(), "index": self.index, "source": self.ctx.id });
        match (&tr, &outcome) {
            (Transition::Failed, Outcome::Fail { detail, output }) => {
                data["detail"] = json!(detail);
                data["consecutive_failures"] = json!(fails);
                if let Some(o) = output {
                    data["untrusted"] = json!({ "output": sanitize_untrusted(&super::text::redact(o), 4096) });
                }
            }
            (Transition::Recovered, Outcome::Ok(detail)) => {
                data["detail"] = json!(detail);
                data["unhealthy_for_s"] = json!(unhealthy_for.map(|ms| ms / 1000));
            }
            _ => {}
        }
        let (ty, sev) = match tr {
            Transition::Failed => ("health.failed", Severity::Error),
            Transition::Recovered => ("health.recovered", Severity::Info),
        };
        let mut ev = self.ctx.event(ty, sev);
        match &self.service {
            Some(s) => {
                data["links"] = links(s);
                ev = ev.service(s).correlation(&format!("health:{s}:{}", self.index));
            }
            None => {
                ev.subject = Some(format!("source/{}", self.ctx.id));
                ev = ev.correlation(&format!("health:{}", self.ctx.id));
            }
        }
        self.ctx.send(ev.data(data));
    }
}

/// Aggregate of a service's checks: unhealthy > starting > unknown > healthy; `none` without checks.
pub fn aggregate(states: &[State]) -> &'static str {
    if states.is_empty() {
        return "none";
    }
    for s in [State::Unhealthy, State::Starting, State::Unknown] {
        if states.contains(&s) {
            return s.as_str();
        }
    }
    "healthy"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail() -> Outcome {
        Outcome::Fail { detail: "HTTP 503".into(), output: None }
    }
    fn ok() -> Outcome {
        Outcome::Ok("HTTP 200".into())
    }

    #[test]
    fn thresholds_and_single_events() {
        let mut m = Machine::new(3, 2, 0, 0);
        assert_eq!(m.state, State::Unknown);
        assert_eq!(m.observe(&ok(), 1), None);
        assert_eq!(m.state, State::Healthy);
        assert_eq!(m.observe(&fail(), 2), None);
        assert_eq!(m.observe(&fail(), 3), None);
        assert_eq!(m.observe(&fail(), 4), Some(Transition::Failed));
        assert_eq!(m.state, State::Unhealthy);
        for t in 5..20 {
            assert_eq!(m.observe(&fail(), t), None, "no event per probe");
        }
        assert_eq!(m.observe(&ok(), 20), None, "recovery needs 2");
        assert_eq!(m.observe(&fail(), 21), None);
        assert_eq!(m.observe(&ok(), 22), None);
        assert_eq!(m.observe(&ok(), 23), Some(Transition::Recovered));
        assert_eq!(m.state, State::Healthy);
        assert_eq!(m.observe(&ok(), 24), None);
    }

    #[test]
    fn errors_do_not_count() {
        let mut m = Machine::new(2, 1, 0, 0);
        m.observe(&fail(), 1);
        m.observe(&Outcome::Error("dns".into()), 2);
        assert_eq!(m.observe(&fail(), 3), Some(Transition::Failed));
    }

    #[test]
    fn start_grace_ignores_failures_and_restarts() {
        let mut m = Machine::new(2, 1, 60, 1_000);
        assert_eq!(m.state, State::Starting);
        for t in [2_000, 30_000, 60_999] {
            assert_eq!(m.observe(&fail(), t), None);
        }
        assert_eq!(m.state, State::Starting);
        assert_eq!(m.observe(&fail(), 61_000), None);
        assert_eq!(m.observe(&fail(), 62_000), Some(Transition::Failed));
        // service restarted: grace again, counters cleared, failed not re-reported
        m.restart_grace(100_000);
        assert_eq!(m.state, State::Starting);
        assert_eq!(m.observe(&fail(), 101_000), None);
        assert_eq!(m.observe(&fail(), 170_000), None);
        assert_eq!(m.observe(&fail(), 171_000), None, "still the same failure episode");
        assert_eq!(m.state, State::Unhealthy);
        assert_eq!(m.observe(&ok(), 172_000), Some(Transition::Recovered));
    }

    #[test]
    fn success_during_grace_is_healthy_without_event() {
        let mut m = Machine::new(3, 3, 60, 0);
        assert_eq!(m.observe(&ok(), 1_000), None);
        assert_eq!(m.state, State::Healthy);
    }

    #[test]
    fn expect_ranges() {
        assert_eq!(parse_expect("200-399").unwrap(), vec![(200, 399)]);
        assert_eq!(parse_expect("200, 401,500-503").unwrap(), vec![(200, 200), (401, 401), (500, 503)]);
        for bad in ["", "abc", "399-200", "99", "200-700"] {
            assert!(parse_expect(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn aggregates() {
        assert_eq!(aggregate(&[]), "none");
        assert_eq!(aggregate(&[State::Healthy, State::Unhealthy]), "unhealthy");
        assert_eq!(aggregate(&[State::Healthy, State::Starting]), "starting");
        assert_eq!(aggregate(&[State::Healthy]), "healthy");
    }

    fn probe(kind: &str, target: &str) -> Probe {
        Probe { kind: kind.into(), target: Some(target.into()), argv: vec![], expect: "200-399".into(), timeout: Duration::from_millis(500) }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_and_tcp_probes_against_local_servers() {
        use axum::{Router, http::StatusCode, routing::get};
        let app = Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route("/bad", get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "no") }))
            .route("/slow", get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let base = format!("http://{addr}");
        assert_eq!(probe("http", &format!("{base}/ok")).run().await, Outcome::Ok("HTTP 200".into()));
        assert!(matches!(probe("http", &format!("{base}/bad")).run().await, Outcome::Fail { ref detail, .. } if detail.starts_with("HTTP 503")));
        let mut p = probe("http", &format!("{base}/bad"));
        p.expect = "200-599".into();
        assert!(matches!(p.run().await, Outcome::Ok(_)));
        assert!(matches!(probe("http", &format!("{base}/slow")).run().await, Outcome::Fail { ref detail, .. } if detail.contains("timed out")));
        assert!(matches!(probe("http", "http://nonexistent.invalid/").run().await, Outcome::Error(_)));
        assert!(matches!(probe("http", "gopher://x").run().await, Outcome::Error(_)));
        assert!(matches!(probe("tcp", &addr.to_string()).run().await, Outcome::Ok(_)));
        // a port nobody listens on
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        assert!(matches!(probe("tcp", &free.to_string()).run().await, Outcome::Fail { .. }));
        assert!(matches!(probe("http", &format!("http://{free}/")).run().await, Outcome::Fail { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn command_probe() {
        let mut p = probe("command", "");
        p.argv = vec!["/bin/sh".into(), "-c".into(), "echo bad; exit 2".into()];
        assert_eq!(p.run().await, Outcome::Fail { detail: "exit 2".into(), output: Some("bad".into()) });
        p.argv = vec!["/usr/bin/true".into()];
        if std::path::Path::new("/usr/bin/true").exists() {
            assert_eq!(p.run().await, Outcome::Ok("exit 0".into()));
        }
        p.argv = vec!["/no/such/binary".into()];
        assert!(matches!(p.run().await, Outcome::Error(_)));
    }

    #[test]
    fn check_emits_events_only_on_crossings() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("mini".into(), tx, Arc::default(), "health:asr:0", "health");
        let c = Check {
            ctx,
            service: Some("asr".into()),
            index: 0,
            probe: probe("http", "http://127.0.0.1:1/health"),
            interval: Duration::from_secs(1),
            machine: Arc::new(Mutex::new(Machine::new(2, 1, 0, 0))),
        };
        for t in 1..6 {
            c.handle(fail(), t);
        }
        c.handle(Outcome::Error("dns".into()), 6);
        c.handle(ok(), 7);
        let evs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let types: Vec<&str> = evs.iter().map(|e| e.ty.as_str()).collect();
        assert_eq!(types, ["health.failed", "source.unavailable", "source.recovered", "health.recovered"]);
        assert_eq!(evs[0].service.as_deref(), Some("asr"));
        assert_eq!(evs[0].data["consecutive_failures"], 2);
        assert_eq!(evs[0].data["links"]["service"], "/v1/services/asr");
    }
}
