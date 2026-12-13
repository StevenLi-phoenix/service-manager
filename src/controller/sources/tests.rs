//! Integration tests of `Sources`: isolation, health through the public API, node sources.

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::model::spec::{LogOpts, SourceSpec};

fn service(id: &str, health: serde_json::Value) -> ServiceSpec {
    serde_json::from_value(json!({
        "id": id, "node": "n", "runtime": "launchd", "exec": {"argv": ["/bin/true"]}, "health": health,
    }))
    .unwrap()
}

fn src(id: &str, kind: &str, interval_s: u32, config: serde_json::Value) -> SourceSpec {
    SourceSpec { id: id.into(), kind: kind.into(), enabled: true, interval_s, config }
}

async fn wait_for(mut f: impl FnMut() -> bool, max: Duration) -> bool {
    let t0 = std::time::Instant::now();
    while t0.elapsed() < max {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

#[tokio::test(flavor = "current_thread")]
async fn hung_source_does_not_block_others() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut s = Sources::new("n", tx);
    // a command source whose run hangs far past its timeout, and a healthy tcp check beside it
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let _ = l.accept().await;
        }
    });
    s.apply_node(&NodeSpec {
        node: "n".into(),
        sources: vec![
            src("hang", "command", 1, json!({"argv": ["/bin/sleep", "60"], "timeout_s": 1, "queue": {"name": "q", "active": ["running"]}})),
            src("bad-kind", "nonsense", 1, json!({})),
            src("off", "cert", 1, json!({"target": "x"})),
        ],
    });
    let mut off = s.nodes.get("off").unwrap().spec.clone();
    off.enabled = false;
    s.apply_node(&NodeSpec {
        node: "n".into(),
        sources: vec![
            src("hang", "command", 1, json!({"argv": ["/bin/sleep", "60"], "timeout_s": 1, "queue": {"name": "q", "active": ["running"]}})),
            src("bad-kind", "nonsense", 1, json!({})),
            off,
            src("tcp-ok", "tcp", 1, json!({"target": addr})),
        ],
    });
    let mut svc = service("asr", json!([{"kind": "tcp", "target": addr, "interval_s": 1, "failure_threshold": 1}]));
    svc.logs = LogOpts::default();
    s.apply_service(&svc, LogInput::None);
    // the tcp checks succeed while the hung command source is still inside its first run
    assert!(wait_for(|| s.health("asr") == "healthy", Duration::from_secs(3)).await, "health={}", s.health("asr"));
    let ok = |s: &Sources, id: &str| s.statuses().iter().any(|st| st.id == id && st.state == "ok" && st.last_ok_ms.is_some());
    assert!(wait_for(|| ok(&s, "tcp-ok"), Duration::from_secs(3)).await);
    // the hanging command is killed at its timeout and the source marked failing
    assert!(wait_for(|| s.statuses().iter().any(|st| st.id == "hang" && st.state == "failing"), Duration::from_secs(5)).await);
    let st = s.statuses();
    let by = |id: &str| st.iter().find(|x| x.id == id).unwrap().clone();
    assert_eq!(by("bad-kind").state, "failing");
    assert!(by("bad-kind").last_error.unwrap().contains("unknown source kind"));
    assert_eq!(by("off").state, "disabled");
    assert!(by("hang").last_error.unwrap().contains("timed out"));
    // healthy tcp check kept probing while the other source hung
    assert_eq!(s.health("asr"), "healthy");
    let types: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.ty).collect();
    assert!(types.iter().filter(|t| *t == "source.unavailable").count() >= 2, "{types:?}");
    assert!(!types.iter().any(|t| t.starts_with("health.")), "{types:?}");
    s.remove_service("asr");
    assert_eq!(s.health("asr"), "none");
}

#[tokio::test(flavor = "current_thread")]
async fn health_failure_grace_and_restart_via_public_api() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut s = Sources::new("n", tx);
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
    let svc = service("api", json!([{"kind": "tcp", "target": free, "interval_s": 1, "timeout_s": 1, "failure_threshold": 2, "start_grace_s": 1}]));
    s.apply_service(&svc, LogInput::None);
    assert_eq!(s.health("api"), "starting");
    assert!(wait_for(|| s.health("api") == "unhealthy", Duration::from_secs(6)).await);
    let ev = rx.recv().await.unwrap();
    assert_eq!((ev.ty.as_str(), ev.service.as_deref()), ("health.failed", Some("api")));
    // a restart opens a new grace window
    s.service_started("api");
    assert_eq!(s.health("api"), "starting");
    // re-applying the same spec keeps the running checks and their state
    s.apply_service(&svc, LogInput::None);
    assert_eq!(s.health("api"), "starting");
    // desired=stopped: no checks
    let mut stopped = svc.clone();
    stopped.desired = Desired::Stopped;
    s.apply_service(&stopped, LogInput::None);
    assert_eq!(s.health("api"), "none");
    assert!(!s.statuses().iter().any(|st| st.id.starts_with("health:api")));
}

#[tokio::test(flavor = "current_thread")]
async fn node_command_check_and_log_source_and_gauges() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut s = Sources::new("n", tx);
    let d = std::env::temp_dir().join(format!("sm-sources-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let log = d.join("app.log");
    std::fs::write(&log, "").unwrap();
    s.apply_node(&NodeSpec {
        node: "n".into(),
        sources: vec![
            src("probe", "command", 1, json!({"argv": ["/bin/sh", "-c", "exit 1"], "failure_threshold": 1})),
            src("applog", "log", 1, json!({"paths": [log], "format": "auto"})),
        ],
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&log, "2026-12-12 10:00:00,000 ERROR boom 12345\n").unwrap();
    let mut got = vec![];
    assert!(
        wait_for(
            || {
                got.extend(std::iter::from_fn(|| rx.try_recv().ok()));
                got.iter().any(|e| e.ty == "health.failed") && got.iter().any(|e| e.ty == "log.error")
            },
            Duration::from_secs(6)
        )
        .await,
        "{:?}",
        got.iter().map(|e| &e.ty).collect::<Vec<_>>()
    );
    let hf = got.iter().find(|e| e.ty == "health.failed").unwrap();
    assert_eq!(hf.subject.as_deref(), Some("source/probe"));
    assert_eq!(hf.service, None);
    assert!(s.gauges().iter().any(|g| g.name == "log.lines" && g.value == 1.0));
    // removing a node source forgets its status
    s.apply_node(&NodeSpec { node: "n".into(), sources: vec![] });
    assert!(s.statuses().is_empty());
    std::fs::remove_dir_all(&d).unwrap();
}

/// A source whose run never returns (ignores everything) is cut off by the runner's per-run
/// timeout, marked failing, and keeps being retried, while a sibling source keeps ticking.
#[tokio::test(flavor = "current_thread")]
async fn runner_timeout_isolates_a_run_that_never_returns() {
    use super::core::{Tick, run_periodic};
    use std::sync::atomic::{AtomicU32, Ordering};
    struct Hang(Arc<AtomicU32>);
    impl Tick for Hang {
        async fn tick(&mut self, _: &Ctx) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        }
    }
    struct Count(Arc<AtomicU32>);
    impl Tick for Count {
        async fn tick(&mut self, _: &Ctx) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let s = Sources::new("n", tx);
    let (hangs, ticks) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let ms = Duration::from_millis;
    let a = tokio::spawn(run_periodic(s.ctx("hang", "test"), Hang(hangs.clone()), ms(10), ms(100)));
    let b = tokio::spawn(run_periodic(s.ctx("count", "test"), Count(ticks.clone()), ms(10), ms(100)));
    tokio::time::sleep(ms(400)).await;
    assert!(ticks.load(Ordering::SeqCst) >= 10, "sibling kept running");
    assert!(hangs.load(Ordering::SeqCst) >= 2, "hung source retried after its timeout");
    let st = s.statuses();
    assert_eq!(st.iter().find(|x| x.id == "hang").unwrap().state, "failing");
    assert_eq!(st.iter().find(|x| x.id == "count").unwrap().state, "ok");
    assert_eq!(rx.try_recv().unwrap().ty, "source.unavailable");
    a.abort();
    b.abort();
}

#[test]
fn outside_a_runtime_nothing_panics() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut s = Sources::new("n", tx);
    s.apply_service(&service("x", json!([{"kind": "http", "target": "http://127.0.0.1:1/"}])), LogInput::Files(vec![]));
    assert_eq!(s.health("x"), "unknown");
    s.service_started("x");
    s.remove_service("x");
}
