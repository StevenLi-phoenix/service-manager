//! Engine tests: every rule kind, `for` and hysteresis, restart persistence, silence/ack/repeat
//! timing. Time is injected; nothing sleeps.

use super::*;
use crate::collect::Kind;

pub(crate) const EVENTS_SCHEMA: &str = "CREATE TABLE events (seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, time_ms INTEGER NOT NULL,
  type TEXT NOT NULL, node TEXT, service TEXT, severity INTEGER NOT NULL, json TEXT NOT NULL)";

const T0: i64 = 1_800_000_000_000;
const S: i64 = 1000;
const M: i64 = 60 * S;

fn db() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(EVENTS_SCHEMA).unwrap();
    c
}

fn engine(db: &Connection, rules: Vec<Rule>) -> AlertEngine {
    AlertEngine::with_rules(db, rules, T0, false).unwrap()
}

/// Stores an event like hub-core does (assigns seq) and returns it.
pub(crate) fn store_ev(db: &Connection, ty: &str, node: Option<&str>, service: Option<&str>, sev: Severity, t: i64) -> Event {
    let mut e = Event::new(ty, "/service-manager/test/x", sev);
    e.id = ulid(t);
    e.time = rfc3339(t);
    e.node = node.map(Into::into);
    if let Some(s) = service {
        e = e.service(s);
    }
    db.execute(
        "INSERT INTO events (id, time_ms, type, node, service, severity, json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}')",
        params![e.id, t, e.ty, e.node, e.service, sev.as_i64()],
    )
    .unwrap();
    let seq = db.last_insert_rowid();
    e.seq = Some(seq);
    db.execute("UPDATE events SET json = ?1 WHERE seq = ?2", params![serde_json::to_string(&e).unwrap(), seq]).unwrap();
    e
}

fn ser(name: &str, labels: &[(&str, &str)]) -> Series {
    Series { name: name.into(), labels: labels.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), unit: String::new(), kind: Kind::Gauge }
}

fn frame(e: &mut AlertEngine, db: &Connection, node: &str, t: i64, cols: &[(&str, &[(&str, &str)], f64)]) -> Vec<Event> {
    let columns: Vec<Series> = cols.iter().map(|(n, l, _)| ser(n, l)).collect();
    let values: Vec<f32> = cols.iter().map(|(_, _, v)| *v as f32).collect();
    e.on_frame_at(db, node, t, &columns, &values)
}

fn types(evs: &[Event]) -> Vec<&str> {
    evs.iter().map(|e| e.ty.as_str()).collect()
}

fn rule(text: &str) -> Vec<Rule> {
    rules::parse(text).unwrap()
}

fn only<'a>(evs: &'a [Event], ty: &str) -> Vec<&'a Event> {
    evs.iter().filter(|e| e.ty == ty).collect()
}

#[test]
fn threshold_for_and_hysteresis() {
    let db = db();
    let mut e = engine(
        &db,
        rule(
            r#"[[rule]]
id = "hot"
kind = "threshold"
severity = "warning"
metric = "node.cpu.utilization"
op = ">"
value = 0.9
for = "30s"
resolve_value = 0.7
resolve_for = "20s"
"#,
        ),
    );
    let cpu = |e: &mut AlertEngine, t: i64, v: f64| frame(e, &db, "mini", T0 + t * S, &[("node.cpu.utilization", &[], v)]);
    // a single 10 s spike: pending, then back to inactive
    assert!(cpu(&mut e, 0, 0.5).is_empty());
    assert!(cpu(&mut e, 10, 0.95).is_empty());
    assert_eq!(e.list_at(&db, T0 + 10 * S)[0]["state"], "pending");
    assert!(cpu(&mut e, 20, 0.5).is_empty());
    assert_eq!(e.list_at(&db, T0 + 20 * S), json!([]));
    // sustained: fires after `for` = 30 s
    for t in [30, 40, 50] {
        assert!(cpu(&mut e, t, 0.95).is_empty(), "t={t}");
    }
    let out = cpu(&mut e, 60, 0.95);
    assert_eq!(types(&out), vec!["resource.threshold"]);
    let fp = out[0].correlationid.clone().unwrap();
    assert_eq!(out[0].node.as_deref(), Some("mini"));
    assert!(e.tick_at(&db, T0 + 60 * S).is_empty(), "group_wait holds the notification");
    let out = e.tick_at(&db, T0 + 90 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].correlationid.as_deref(), Some(fp.as_str()));
    assert_eq!(out[0].data["fingerprint"], json!(fp));
    assert_eq!(out[0].data["notice"], "new");
    assert_eq!(out[0].data["trigger"]["type"], "resource.threshold");
    // between resolve (0.7) and fire (0.9): stays firing
    for t in (100..=150).step_by(10) {
        assert!(cpu(&mut e, t, 0.8).is_empty());
        assert!(e.tick_at(&db, T0 + t * S).is_empty());
    }
    // below 0.7, but only 10 s: not yet; then back up resets resolve_for
    assert!(cpu(&mut e, 160, 0.6).is_empty());
    assert!(cpu(&mut e, 170, 0.6).is_empty());
    assert!(cpu(&mut e, 175, 0.8).is_empty());
    assert!(cpu(&mut e, 180, 0.6).is_empty());
    assert!(cpu(&mut e, 190, 0.6).is_empty());
    let out = cpu(&mut e, 200, 0.6);
    assert_eq!(types(&out), vec!["resource.recovered", "alert.resolved"]);
    assert_eq!(out[1].correlationid.as_deref(), Some(fp.as_str()));
    assert_eq!(e.list_at(&db, T0 + 200 * S)[0]["state"], "resolved");
}

#[test]
fn window_average_ignores_spikes_and_fires_once() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let mut all = Vec::new();
    let mut t = 0;
    // 10 min idle, one 5 s spike to 100%
    while t < 600 {
        all.extend(frame(&mut e, &db, "mini", T0 + t * S, &[("node.cpu.utilization", &[], 0.1)]));
        all.extend(e.tick_at(&db, T0 + t * S));
        t += 10;
    }
    all.extend(frame(&mut e, &db, "mini", T0 + 605 * S, &[("node.cpu.utilization", &[], 1.0)]));
    assert!(all.is_empty(), "{:?}", types(&all));
    // 15 min at full load, then idle for 30 min, ticking every 5 s
    let mut t = 610;
    while t < 610 + 45 * 60 {
        let v = if t < 610 + 15 * 60 { 1.0 } else { 0.1 };
        if t % 10 == 0 {
            all.extend(frame(&mut e, &db, "mini", T0 + t * S, &[("node.cpu.utilization", &[], v)]));
        }
        all.extend(e.tick_at(&db, T0 + t * S));
        t += 5;
    }
    assert_eq!(types(&all), vec!["resource.threshold", "alert.fired", "resource.recovered", "alert.resolved"]);
    assert_eq!(all[1].data["rule"], "cpu-high");
    assert_eq!(all[1].severity, Severity::Warning);
}

#[test]
fn ratio_rules_use_cached_denominator() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let total = 16.0 * 1024.0 * 1024.0 * 1024.0;
    // total_bytes is an info series: present only in the first frame
    let mut out = frame(&mut e, &db, "server", T0, &[("node.memory.total_bytes", &[], total), ("node.memory.available_bytes", &[], total * 0.05)]);
    for i in 1..=30 {
        out.extend(frame(&mut e, &db, "server", T0 + i * 10 * S, &[("node.memory.available_bytes", &[], total * 0.05)]));
    }
    let th = only(&out, "resource.threshold");
    assert_eq!(th.len(), 1);
    assert_eq!(th[0].data["rule"], "linux-memory-available-low");
    assert!((th[0].data["value"].as_f64().unwrap() - 0.05).abs() < 1e-3);
    // disk: per-mount labels and fingerprints
    let mut out = Vec::new();
    for i in 0..=13 {
        out.extend(frame(
            &mut e,
            &db,
            "mini",
            T0 + i * 10 * S,
            &[
                ("node.fs.size_bytes", &[("mount", "/")], 100.0 * 1e9),
                ("node.fs.used_bytes", &[("mount", "/")], 96.0 * 1e9),
                ("node.fs.avail_bytes", &[("mount", "/")], 4.0 * 1e9),
                ("node.fs.size_bytes", &[("mount", "/data")], 100.0 * 1e9),
                ("node.fs.used_bytes", &[("mount", "/data")], 10.0 * 1e9),
                ("node.fs.avail_bytes", &[("mount", "/data")], 90.0 * 1e9),
            ],
        ));
    }
    let rules: Vec<&str> = only(&out, "resource.threshold").iter().map(|e| e.data["rule"].as_str().unwrap()).collect();
    assert_eq!(rules.len(), 3, "{rules:?}");
    let fps: HashSet<&str> = only(&out, "resource.threshold").iter().map(|e| e.correlationid.as_deref().unwrap()).collect();
    assert_eq!(fps.len(), 1, "the three disk rules share one alert for mount /");
    let fired = e.tick_at(&db, T0 + 200 * S);
    let fired: Vec<&Event> = fired.iter().filter(|e| e.ty == "alert.fired" && e.node.as_deref() == Some("mini")).collect();
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].severity, Severity::Critical);
    assert_eq!(fired[0].data["labels"]["mount"], "/");
}

#[test]
fn event_count_crash_loop() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let mut out = Vec::new();
    for i in 0..2 {
        let ev = store_ev(&db, "service.crashed", Some("mini"), Some("asr"), Severity::Error, T0 + i * M);
        out.extend(e.on_event_at(&db, &ev, T0 + i * M));
    }
    // another service's crash does not count
    let other = store_ev(&db, "service.crashed", Some("mini"), Some("bili-svc"), Severity::Error, T0 + 2 * M);
    out.extend(e.on_event_at(&db, &other, T0 + 2 * M));
    assert!(out.is_empty());
    let third = store_ev(&db, "service.crashed", Some("mini"), Some("asr"), Severity::Error, T0 + 3 * M);
    assert!(e.on_event_at(&db, &third, T0 + 3 * M).is_empty(), "alert recorded, notification waits for group_wait");
    // the same event delivered again does not count twice nor open a second alert
    assert!(e.on_event_at(&db, &third, T0 + 3 * M).is_empty());
    let out = e.tick_at(&db, T0 + 3 * M + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].severity, Severity::Error);
    assert_eq!(out[0].service.as_deref(), Some("asr"));
    assert_eq!(out[0].data["rule"], "crash-loop");
    assert_eq!(out[0].data["trigger"]["id"], json!(third.id));
    assert_eq!(out[0].data["value"], json!(3.0));
    // window (10 min) slides past the first crash: resolves
    assert!(e.tick_at(&db, T0 + 9 * M).is_empty());
    let out = e.tick_at(&db, T0 + 10 * M + S);
    assert_eq!(types(&out), vec!["alert.resolved"]);
}

#[test]
fn event_state_health_and_node_offline_for() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let failed = store_ev(&db, "health.failed", Some("mini"), Some("kaorou-api"), Severity::Error, T0);
    assert!(e.on_event_at(&db, &failed, T0).is_empty());
    let dup = store_ev(&db, "health.failed", Some("mini"), Some("kaorou-api"), Severity::Error, T0 + S);
    assert!(e.on_event_at(&db, &dup, T0 + S).is_empty());
    let out = e.tick_at(&db, T0 + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    let fp = out[0].correlationid.clone().unwrap();
    assert_eq!(out[0].data["trigger"]["id"], json!(failed.id));
    assert_eq!(out[0].data["trigger"]["seq"], json!(failed.seq));
    assert_eq!(out[0].subject.as_deref(), Some("service/kaorou-api"));
    let rec = store_ev(&db, "health.recovered", Some("mini"), Some("kaorou-api"), Severity::Info, T0 + M);
    let out = e.on_event_at(&db, &rec, T0 + M);
    assert_eq!(types(&out), vec!["alert.resolved"]);
    assert_eq!(out[0].correlationid.as_deref(), Some(fp.as_str()));
    assert_eq!(out[0].data["resolved_by"]["id"], json!(rec.id));

    // node.offline needs 2 min: back online after 90 s → nothing at all
    let off = store_ev(&db, "node.offline", Some("phm"), None, Severity::Warning, T0 + 2 * M);
    assert!(e.on_event_at(&db, &off, T0 + 2 * M).is_empty());
    assert!(e.tick_at(&db, T0 + 3 * M).is_empty());
    let on = store_ev(&db, "node.online", Some("phm"), None, Severity::Info, T0 + 3 * M + 30 * S);
    assert!(e.on_event_at(&db, &on, T0 + 3 * M + 30 * S).is_empty());
    assert!(e.tick_at(&db, T0 + 10 * M).is_empty());
    // offline for longer: fires critical after 2 min (+ group_wait)
    let off = store_ev(&db, "node.offline", Some("phm"), None, Severity::Warning, T0 + 20 * M);
    assert!(e.on_event_at(&db, &off, T0 + 20 * M).is_empty());
    assert!(e.tick_at(&db, T0 + 21 * M).is_empty());
    assert!(e.tick_at(&db, T0 + 22 * M + 5 * S).is_empty(), "firing, waiting group_wait");
    let out = e.tick_at(&db, T0 + 22 * M + 35 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].severity, Severity::Critical);
    assert_eq!(out[0].node.as_deref(), Some("phm"));
}

/// The payloads of `sources::health` and `sources::core`: `data.source` names the check or source.
fn source_ev(db: &Connection, ty: &str, service: Option<&str>, source: &str, t: i64) -> Event {
    let sev = if ty.ends_with("recovered") { Severity::Info } else { Severity::Error };
    let mut e = store_ev(db, ty, Some("phm"), service, sev, t);
    e.source = "/service-manager/phm/http".into();
    e.data = json!({"check": {"kind": "http", "target": format!("https://{source}/")}, "index": 0, "kind": "http", "source": source});
    e
}

/// Two checks (or two sources) of one node fail; one recovers. The other is still down and must
/// have, and keep, an alert of its own.
#[test]
fn every_failing_check_and_source_has_its_own_alert() {
    for (service, open, close, wait) in [
        (None, "health.failed", "health.recovered", 0),
        (Some("api"), "health.failed", "health.recovered", 0),
        (None, "source.unavailable", "source.recovered", 5 * M),
    ] {
        let db = db();
        let mut e = engine(&db, rules::defaults());
        for (src, t) in [("site-a", T0), ("site-b", T0 + S)] {
            let ev = source_ev(&db, open, service, src, t);
            e.on_event_at(&db, &ev, t);
        }
        e.tick_at(&db, T0 + S + wait);
        let out = e.tick_at(&db, T0 + 31 * S + wait);
        assert_eq!(types(&out), vec!["alert.fired"], "{open} {service:?}");
        assert_eq!(out[0].data["count"], 2, "{open} {service:?}: one notification lists both: {}", out[0].data);

        let t = T0 + 10 * M;
        let rec = source_ev(&db, close, service, "site-a", t);
        let out = e.on_event_at(&db, &rec, t);
        assert_eq!(types(&out), vec!["alert.resolved"]);
        assert_eq!(out[0].data["labels"]["source"], "site-a");
        let list = e.list_at(&db, t);
        let firing: Vec<&Value> = list.as_array().unwrap().iter().filter(|a| a["state"] == "firing").collect();
        assert_eq!(firing.len(), 1, "{open} {service:?}: site-b is still down: {list}");
        assert_eq!(firing[0]["labels"]["source"], "site-b");
    }
}

#[test]
fn delayed_events_are_marked() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let old = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, T0 - 20 * M);
    e.on_event_at(&db, &old, T0);
    let out = e.tick_at(&db, T0 + 30 * S);
    assert_eq!(out[0].data["delayed"], json!(true));
    // replayed crash burst from long ago is outside the window: no crash-loop alert
    for i in 0..3 {
        let c = store_ev(&db, "service.crashed", Some("mini"), Some("asr"), Severity::Error, T0 - 60 * M + i * S);
        assert!(e.on_event_at(&db, &c, T0).is_empty());
    }
    assert!(e.tick_at(&db, T0 + M).is_empty());
}

#[test]
fn absence_of_frames_skips_offline_nodes() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    frame(&mut e, &db, "mini", T0, &[("node.cpu.utilization", &[], 0.1)]);
    frame(&mut e, &db, "phm", T0, &[("node.cpu.utilization", &[], 0.1)]);
    let off = store_ev(&db, "node.offline", Some("phm"), None, Severity::Warning, T0 + 60 * S);
    e.on_event_at(&db, &off, T0 + 60 * S);
    assert!(e.tick_at(&db, T0 + 60 * S).is_empty());
    assert!(e.tick_at(&db, T0 + 95 * S).is_empty(), "stale recorded, waiting group_wait");
    let out = e.tick_at(&db, T0 + 125 * S);
    let fired = only(&out, "alert.fired");
    assert_eq!(fired.len(), 1, "{:?}", types(&out));
    assert_eq!(fired[0].data["rule"], "data-stale");
    assert_eq!(fired[0].node.as_deref(), Some("mini"));
    let out = frame(&mut e, &db, "mini", T0 + 130 * S, &[("node.cpu.utilization", &[], 0.1)]);
    assert_eq!(types(&out), vec!["alert.resolved"]);
}

#[test]
fn absence_of_frames_restarts_clock_when_node_comes_back_online() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let three_h = 180 * M;
    let stale_fired = |evs: &[Event]| evs.iter().any(|e| e.ty == "alert.fired" && e.data["rule"] == "data-stale");
    frame(&mut e, &db, "laptop", T0, &[("node.cpu.utilization", &[], 0.1)]);
    let off = store_ev(&db, "node.offline", Some("laptop"), None, Severity::Warning, T0 + 60 * S);
    assert!(e.on_event_at(&db, &off, T0 + 60 * S).is_empty());
    // Offline for three hours (`alert.fired` here is the node-offline rule, not data-stale):
    // the stale rule skips the node and must not count that time.
    assert!(!stale_fired(&e.tick_at(&db, T0 + 2 * M)));
    assert!(!stale_fired(&e.tick_at(&db, T0 + 120 * M)));
    assert!(!stale_fired(&e.tick_at(&db, T0 + three_h - 5 * S)));
    let on = store_ev(&db, "node.online", Some("laptop"), None, Severity::Info, T0 + three_h);
    assert!(!stale_fired(&e.on_event_at(&db, &on, T0 + three_h)));
    // Online again: the 90 s window starts at node.online, not at the last frame before it left.
    assert!(!stale_fired(&e.tick_at(&db, T0 + three_h + 30 * S)));
    assert!(!stale_fired(&e.tick_at(&db, T0 + three_h + 80 * S)));
    assert!(e.tick_at(&db, T0 + three_h + 90 * S).is_empty(), "stale recorded, waiting group_wait");
    let out = e.tick_at(&db, T0 + three_h + 120 * S);
    let fired = only(&out, "alert.fired");
    assert_eq!(fired.len(), 1, "{:?}", types(&out));
    assert_eq!(fired[0].data["rule"], "data-stale");
    assert_eq!(fired[0].node.as_deref(), Some("laptop"));
    assert!(fired[0].data["value"].as_f64().unwrap() < 100.0, "counts online time only: {:?}", fired[0].data["value"]);
    let out = frame(&mut e, &db, "laptop", T0 + three_h + 130 * S, &[("node.cpu.utilization", &[], 0.1)]);
    assert_eq!(types(&out), vec!["alert.resolved"]);
}

#[test]
fn absence_of_events() {
    let db = db();
    let mut e = engine(
        &db,
        rule(
            r#"[[rule]]
id = "no-heartbeat"
kind = "absence"
target = "events"
types = ["app.heartbeat"]
group_by = ["node", "service"]
for = "5m"
severity = "error"
"#,
        ),
    );
    let hb = store_ev(&db, "app.heartbeat", Some("mini"), Some("asr"), Severity::Debug, T0);
    e.on_event_at(&db, &hb, T0);
    assert!(e.tick_at(&db, T0 + 4 * M).is_empty());
    e.tick_at(&db, T0 + 5 * M);
    let out = e.tick_at(&db, T0 + 5 * M + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].service.as_deref(), Some("asr"));
    let hb = store_ev(&db, "app.heartbeat", Some("mini"), Some("asr"), Severity::Debug, T0 + 6 * M);
    assert_eq!(types(&e.on_event_at(&db, &hb, T0 + 6 * M)), vec!["alert.resolved"]);
}

#[test]
fn state_survives_restart() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let failed = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, T0);
    e.on_event_at(&db, &failed, T0);
    assert_eq!(types(&e.tick_at(&db, T0 + 30 * S)), vec!["alert.fired"]);
    let off = store_ev(&db, "node.offline", Some("server"), None, Severity::Warning, T0 + 30 * S);
    e.on_event_at(&db, &off, T0 + 30 * S);
    frame(&mut e, &db, "phm", T0 + 30 * S, &[("node.cpu.utilization", &[], 0.1)]);
    drop(e);

    // hub restarts 10 min later
    let t1 = T0 + 10 * M;
    let mut e = AlertEngine::with_rules(&db, rules::defaults(), t1, false).unwrap();
    let out = e.tick_at(&db, t1);
    // already-notified health alert is not re-announced; pending node-offline (since T0+30 s) fires now;
    // phm's frames stopped during the restart, but the absence clock restarts with the hub
    assert!(out.is_empty(), "{:?}", types(&out));
    let out = e.tick_at(&db, t1 + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].data["rule"], "node-offline");
    let rec = store_ev(&db, "health.recovered", Some("mini"), Some("asr"), Severity::Info, t1 + M);
    let out = e.on_event_at(&db, &rec, t1 + M);
    assert_eq!(types(&out), vec!["alert.resolved"], "notified state persisted across restart");
    // phm absence: 90 s after the restart, not after its last frame
    assert!(only(&e.tick_at(&db, t1 + 80 * S), "alert.fired").is_empty());
    let mut out = e.tick_at(&db, t1 + 95 * S);
    out.extend(e.tick_at(&db, t1 + 130 * S));
    assert_eq!(only(&out, "alert.fired").len(), 1);
    assert_eq!(only(&out, "alert.fired")[0].node.as_deref(), Some("phm"));
}

#[test]
fn removed_rule_resolves_on_open() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let failed = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, T0);
    e.on_event_at(&db, &failed, T0);
    e.tick_at(&db, T0 + 30 * S);
    drop(e);
    let rules: Vec<Rule> = rules::defaults().into_iter().filter(|r| r.id != "health-failed").collect();
    let mut e = AlertEngine::with_rules(&db, rules, T0 + M, false).unwrap();
    assert_eq!(types(&e.tick_at(&db, T0 + M)), vec!["alert.resolved"]);
}

#[test]
fn silence_blocks_notification_until_expiry() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    assert!(e.silence_add_at(&db, &json!({"reason": "x"}), T0).is_err(), "needs a matcher");
    assert!(e.silence_add_at(&db, &json!({"node": "mini", "duration": "1h"}), T0).is_err(), "needs a reason");
    assert!(e.silence_add_at(&db, &json!({"node": "mini", "reason": "x"}), T0).is_err(), "needs a duration");
    let s = e.silence_add_at(&db, &json!({"matchers": {"node": "mini"}, "duration": "1h", "reason": "cutover", "created_by": "test"}), T0).unwrap();
    let sid = s["id"].as_str().unwrap().to_string();
    assert_eq!(s["active"], true);
    let failed = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, T0 + S);
    e.on_event_at(&db, &failed, T0 + S);
    let other = store_ev(&db, "health.failed", Some("server"), Some("dsh"), Severity::Error, T0 + S);
    e.on_event_at(&db, &other, T0 + S);
    let out = e.tick_at(&db, T0 + 40 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].node.as_deref(), Some("server"), "only the unsilenced node is announced");
    for t in (60..3600).step_by(300) {
        assert!(e.tick_at(&db, T0 + t * S).is_empty());
    }
    let list = e.list_at(&db, T0 + 30 * M);
    let mini = list.as_array().unwrap().iter().find(|a| a["labels"]["node"] == "mini").unwrap();
    assert_eq!(mini["state"], "silenced");
    assert_eq!(mini["silenced_by"][0], json!(sid));
    // silence expires while still failing: announced then
    e.tick_at(&db, T0 + 3600 * S);
    let out = e.tick_at(&db, T0 + 3630 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].node.as_deref(), Some("mini"));
    // a silenced alert that resolves without ever being announced stays quiet
    let s2 = e.silence_add_at(&db, &json!({"rule": "crash-loop", "duration_s": 600, "reason": "r"}), T0 + 3700 * S).unwrap();
    for i in 0..3 {
        let c = store_ev(&db, "service.crashed", Some("mini"), Some("asr"), Severity::Error, T0 + 3700 * S + i * S);
        e.on_event_at(&db, &c, T0 + 3700 * S + i * S);
    }
    assert!(e.tick_at(&db, T0 + 3800 * S).is_empty());
    assert!(e.tick_at(&db, T0 + 3700 * S + 11 * M).is_empty(), "resolved silently");
    let listed = e.silence_list(&db);
    assert!(listed.as_array().unwrap().iter().any(|x| x["id"] == s2["id"]));
    assert!(e.silence_delete(&db, &sid).is_ok());
    assert!(e.silence_delete(&db, &sid).is_err());
}

#[test]
fn ack_suppresses_repeats_until_resolve() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    for (node, svc) in [("mini", "asr"), ("server", "dsh")] {
        let f = store_ev(&db, "health.failed", Some(node), Some(svc), Severity::Error, T0);
        e.on_event_at(&db, &f, T0);
    }
    let out = e.tick_at(&db, T0 + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired", "alert.fired"]);
    let fp_mini = out.iter().find(|e| e.node.as_deref() == Some("mini")).unwrap().correlationid.clone().unwrap();
    assert!(e.ack_at(&db, "nope", "me", T0 + M).is_err());
    let a = e.ack_at(&db, &fp_mini, "steven-cli", T0 + M).unwrap();
    assert_eq!(a["acked_by"], "steven-cli");
    let out = e.tick_at(&db, T0 + M + 5 * S);
    assert_eq!(types(&out), vec!["alert.acknowledged"]);
    // no repeats before 12 h
    for h in 1..12 {
        assert!(e.tick_at(&db, T0 + h * 60 * M).is_empty(), "h={h}");
    }
    // at 12 h only the unacknowledged one repeats (after group_wait)
    let t12 = T0 + 30 * S + REPEAT_INTERVAL_MS;
    assert!(e.tick_at(&db, t12).is_empty());
    let out = e.tick_at(&db, t12 + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].node.as_deref(), Some("server"));
    assert_eq!(out[0].data["notice"], "repeat");
    // and again 12 h later, not before
    assert!(e.tick_at(&db, t12 + 6 * 60 * M).is_empty());
    // the ack ends with the alert: resolve, fail again → new alert, announced
    let rec = store_ev(&db, "health.recovered", Some("mini"), Some("asr"), Severity::Info, t12 + 7 * 60 * M);
    assert_eq!(types(&e.on_event_at(&db, &rec, t12 + 7 * 60 * M)), vec!["alert.resolved"]);
    let f = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, t12 + 8 * 60 * M);
    e.on_event_at(&db, &f, t12 + 8 * 60 * M);
    let out = e.tick_at(&db, t12 + 8 * 60 * M + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].data["acked_by"], Value::Null);
    assert!(e.ack_at(&db, &fp_mini, "x", t12 + 9 * 60 * M).is_ok());
}

#[test]
fn escalation_and_grouping() {
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let mut out = Vec::new();
    let mut t = 0;
    // pressure warning (1) for 4 min, then critical (2)
    while t <= 600 {
        let p = if t < 400 { 1.0 } else { 2.0 };
        out.extend(frame(&mut e, &db, "mini", T0 + t * S, &[("node.memory.pressure", &[], p)]));
        if t % 5 == 0 {
            out.extend(e.tick_at(&db, T0 + t * S));
        }
        t += 10;
    }
    let fired = only(&out, "alert.fired");
    assert_eq!(fired.len(), 2, "{:?}", types(&out));
    assert_eq!(fired[0].severity, Severity::Warning);
    assert_eq!(fired[0].data["notice"], "new");
    assert_eq!(fired[1].severity, Severity::Critical);
    assert_eq!(fired[1].data["notice"], "escalated");
    assert_eq!(fired[1].data["escalated_from"], "warning");
    assert_eq!(fired[0].correlationid, fired[1].correlationid, "one alert, one fingerprint");
    assert_eq!(fired[1].data["rule"], "macos-memory-pressure");

    // two different alerts on one node within group_wait → one notification
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(EVENTS_SCHEMA).unwrap();
    let mut e = engine(&db, rules::defaults());
    let a = store_ev(&db, "health.failed", Some("mini"), Some("asr"), Severity::Error, T0);
    e.on_event_at(&db, &a, T0);
    let b = store_ev(&db, "health.failed", Some("mini"), Some("meme-wiki"), Severity::Error, T0 + 10 * S);
    e.on_event_at(&db, &b, T0 + 10 * S);
    assert!(e.tick_at(&db, T0 + 25 * S).is_empty());
    let out = e.tick_at(&db, T0 + 30 * S);
    assert_eq!(types(&out), vec!["alert.fired"]);
    assert_eq!(out[0].data["count"], 2);
    assert_eq!(out[0].data["alerts"].as_array().unwrap().len(), 2);
    assert_eq!(out[0].service, None, "a group spans services");
    // an alert resolving inside group_wait is never announced, neither fired nor resolved
    let c = store_ev(&db, "health.failed", Some("mini"), Some("digest-llm"), Severity::Error, T0 + M);
    e.on_event_at(&db, &c, T0 + M);
    let r = store_ev(&db, "health.recovered", Some("mini"), Some("digest-llm"), Severity::Info, T0 + M + 10 * S);
    assert!(e.on_event_at(&db, &r, T0 + M + 10 * S).is_empty());
    assert!(e.tick_at(&db, T0 + 2 * M).is_empty());
}

#[test]
fn rules_file_errors_fail_open() {
    let dir = std::env::temp_dir().join(format!("sm-alert-rules-{}", ulid(now_ms())));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("rules.toml");
    std::fs::write(&p, "[[rule]]\nid = \"x\"\nkind = \"bogus\"\nseverity = \"warning\"\n").unwrap();
    let db = db();
    assert!(AlertEngine::open(&db, &AlertConfig { rules_path: Some(p.clone()) }).is_err());
    std::fs::write(&p, "defaults = true\ndisable = [\"cpu-high\"]\n").unwrap();
    let e = AlertEngine::open(&db, &AlertConfig { rules_path: Some(p.clone()) }).unwrap();
    assert_eq!(e.rules.len(), rules::defaults().len() - 1);
    assert!(AlertEngine::open(&db, &AlertConfig { rules_path: None }).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn alert_events_do_not_feed_rules() {
    let db = db();
    let mut e = engine(&db, rule("[[rule]]\nid = \"all\"\nkind = \"event_count\"\ntypes = [\"*\"]\ncount = 1\nwindow = \"1m\"\nseverity = \"warning\"\n"));
    let x = store_ev(&db, "alert.fired", Some("mini"), None, Severity::Error, T0);
    assert!(e.on_event_at(&db, &x, T0).is_empty());
    assert!(e.tick_at(&db, T0 + M).is_empty());
}

#[test]
fn engine_is_send_and_answers_maintenance_queries() {
    fn is_send<T: Send>() {}
    is_send::<AlertEngine>();
    let db = db();
    let mut e = engine(&db, rules::defaults());
    e.silence_add_at(&db, &json!({"node": "mini", "duration": "30m", "reason": "cutover"}), T0).unwrap();
    e.silence_add_at(&db, &json!({"node": "server", "service": "dsh", "duration": "30m", "reason": "upgrade"}), T0).unwrap();
    e.silence_add_at(&db, &json!({"rule": "cpu-high", "duration": "30m", "reason": "load test"}), T0).unwrap();
    assert!(e.is_silenced(&db, &[("node", "mini"), ("service", "asr")], T0 + M));
    assert!(e.is_silenced(&db, &[("node", "server"), ("service", "dsh")], T0 + M));
    assert!(!e.is_silenced(&db, &[("node", "server"), ("service", "other")], T0 + M));
    assert!(!e.is_silenced(&db, &[("node", "phm")], T0 + M), "a rule-only silence is not a maintenance window");
    assert!(!e.is_silenced(&db, &[("node", "mini")], T0 + 31 * M), "expired");
    assert!(!e.is_silenced(&db, &[("node", "mini")], T0 - M), "not started");
}

const DISK_RULES_WIDE: &str = r#"
[[rule]]
id = "disk-used-90"
alert = "disk-full"
kind = "threshold"
severity = "warning"
metric = "node.fs.used_bytes"
divide_by = "node.fs.size_bytes"
op = ">"
value = 0.9
resolve_value = 0.88

[[rule]]
id = "disk-avail-low"
alert = "disk-full"
kind = "threshold"
severity = "warning"
metric = "node.fs.avail_bytes"
op = "<"
value = 5e9
for = "2m"
resolve_value = 6e9
"#;

fn narrowed_disk_rules() -> Vec<Rule> {
    rule(&DISK_RULES_WIDE.replace("op = \"<\"", "labels = { node = \"mini\" }\nop = \"<\""))
}

fn disk(e: &mut AlertEngine, db: &Connection, node: &str, mount: &str, t: i64, used_pct: f64, avail: f64) -> Vec<Event> {
    let l: &[(&str, &str)] = &[("mount", mount)];
    frame(e, db, node, t, &[("node.fs.size_bytes", l, 100e9), ("node.fs.used_bytes", l, used_pct * 1e9), ("node.fs.avail_bytes", l, avail)])
}

#[test]
fn narrowed_rules_resolve_stale_conditions_on_open() {
    let db = db();
    let mut e = engine(&db, rule(DISK_RULES_WIDE));
    let mut out = Vec::new();
    for i in 0..=15 {
        let t = T0 + i * 10 * S;
        out.extend(disk(&mut e, &db, "openwrt", "/", t, 95.0, 1e9)); // both rules fire
        out.extend(disk(&mut e, &db, "phm", "/boot", t, 50.0, 0.5e9)); // only disk-avail-low
        if i >= 12 {
            out.extend(disk(&mut e, &db, "server", "/boot", t, 8.0, 0.9e9)); // pending at restart
        }
    }
    out.extend(e.tick_at(&db, T0 + 150 * S));
    out.extend(e.tick_at(&db, T0 + 180 * S));
    assert_eq!(only(&out, "alert.fired").len(), 2, "{:?}", types(&out));
    let list = e.list_at(&db, T0 + 180 * S);
    let states: Vec<(String, String)> = list.as_array().unwrap().iter().map(|a| (a["labels"]["node"].as_str().unwrap().to_string(), a["state"].as_str().unwrap().to_string())).collect();
    assert!(states.contains(&("server".into(), "pending".into())), "{states:?}");
    let openwrt_fp = fingerprint("disk-full", &vec![("mount".into(), "/".into()), ("node".into(), "openwrt".into())]);
    assert_eq!(e.alerts[&openwrt_fp].members.len(), 2, "openwrt / alert has two firing conditions");
    drop(e);

    // reopen with disk-avail-low scoped to mini (the live rehearsal's change)
    let t1 = T0 + 10 * M;
    let mut e = AlertEngine::with_rules(&db, narrowed_disk_rules(), t1, false).unwrap();
    let out = e.tick_at(&db, t1);
    assert_eq!(types(&out), vec!["alert.resolved"], "only phm /boot resolves: openwrt / still has disk-used-90");
    assert_eq!(out[0].node.as_deref(), Some("phm"));
    assert_eq!(out[0].data["reason"], "rule_changed");
    let list = e.list_at(&db, t1);
    let arr = list.as_array().unwrap();
    assert!(!arr.iter().any(|a| a["state"] == "pending"), "server /boot pending state cleared silently");
    let ow = arr.iter().find(|a| a["fingerprint"] == json!(openwrt_fp)).unwrap();
    assert_eq!(ow["state"], "firing");
    assert_eq!(ow["rules"], json!(["disk-used-90"]));
    let left: i64 = db.query_row("SELECT COUNT(*) FROM alert_conditions WHERE rule_id = 'disk-avail-low'", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0, "stale condition rows deleted");
    // fresh frames: nothing comes back; openwrt resolves normally once its last condition clears
    let mut out = Vec::new();
    for i in 1..=3 {
        out.extend(disk(&mut e, &db, "phm", "/boot", t1 + i * 10 * S, 50.0, 0.5e9));
        out.extend(disk(&mut e, &db, "server", "/boot", t1 + i * 10 * S, 8.0, 0.9e9));
        out.extend(disk(&mut e, &db, "openwrt", "/", t1 + i * 10 * S, 95.0, 1e9));
    }
    out.extend(e.tick_at(&db, t1 + M));
    assert!(out.is_empty(), "{:?}", types(&out));
    let out = disk(&mut e, &db, "openwrt", "/", t1 + 2 * M, 50.0, 1e9);
    assert_eq!(types(&out), vec!["resource.recovered", "alert.resolved"]);
    assert_eq!(out[1].data["reason"], "cleared");
}

#[test]
fn selector_change_resolves_on_open() {
    let db = db();
    let mut e = engine(&db, rule(DISK_RULES_WIDE));
    for i in 0..=2 {
        disk(&mut e, &db, "openwrt", "/", T0 + i * 10 * S, 95.0, 50e9);
    }
    assert_eq!(only(&e.tick_at(&db, T0 + 60 * S), "alert.fired").len(), 1);
    drop(e);
    let moved = DISK_RULES_WIDE.replace("metric = \"node.fs.used_bytes\"", "metric = \"node.fs.inodes_used\"");
    let mut e = AlertEngine::with_rules(&db, rule(&moved), T0 + 2 * M, false).unwrap();
    let out = e.tick_at(&db, T0 + 2 * M);
    assert_eq!(types(&out), vec!["alert.resolved"]);
    assert_eq!(out[0].data["reason"], "rule_changed");
}

#[test]
fn uncovered_conditions_resolve_when_frames_arrive() {
    // Rules change only on open, which already drops stale conditions; this covers the frame path
    // for a condition that slipped through (e.g. a row written by an older binary).
    let db = db();
    let mut e = engine(&db, narrowed_disk_rules());
    let labels: Labels = vec![("mount".into(), "/boot".into()), ("node".into(), "phm".into())];
    let key = cond_key("disk-avail-low", &labels);
    let c = Cond { rule_id: "disk-avail-low".into(), selector: None, labels: labels.clone(), state: CondState::Firing, since: T0, resolve_since: None, value: Some(1.0), trigger: None, delayed: false };
    e.conds.insert(key.clone(), c);
    let mut out = Vec::new();
    e.refresh_alert(&db, "disk-full", &labels, T0, None, false, &mut out);
    out.extend(e.tick_at(&db, T0 + 30 * S));
    assert_eq!(types(&out), vec!["alert.fired"]);
    let out = disk(&mut e, &db, "phm", "/boot", T0 + M, 50.0, 0.5e9);
    assert_eq!(types(&out), vec!["alert.resolved"]);
    assert_eq!(out[0].data["reason"], "rule_changed");
    assert!(!e.conds.contains_key(&key));
}

#[test]
fn old_condition_rows_migrate() {
    // hub.db from before the selector column: the column is added and old rows still load.
    let db = db();
    db.execute_batch(
        "CREATE TABLE alert_conditions (key TEXT PRIMARY KEY, rule_id TEXT NOT NULL, labels TEXT NOT NULL, state TEXT NOT NULL,
           since INTEGER NOT NULL, resolve_since INTEGER, value REAL, trigger TEXT, delayed INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    let labels: Labels = vec![("node".into(), "mini".into()), ("service".into(), "asr".into())];
    db.execute(
        "INSERT INTO alert_conditions (key, rule_id, labels, state, since) VALUES (?1, 'health-failed', ?2, 'pending', ?3)",
        params![cond_key("health-failed", &labels), labels_json(&labels).to_string(), T0],
    )
    .unwrap();
    let e = engine(&db, rules::defaults());
    assert_eq!(e.conds.len(), 1);
    let sel: Option<String> = db.query_row("SELECT selector FROM alert_conditions", [], |r| r.get(0)).unwrap();
    assert_eq!(sel.as_deref(), Some("event_state:health.failed|health.recovered|node,service,data.source"));
}

#[test]
fn conditions_from_before_per_source_grouping_are_closed() {
    // Opened by a hub that grouped health checks by node and service only: no event can close it now.
    let db = db();
    let mut e = engine(&db, rules::defaults());
    let labels: Labels = vec![("node".into(), "phm".into())];
    let failed = store_ev(&db, "health.failed", Some("phm"), None, Severity::Error, T0); // no data.source
    e.on_event_at(&db, &failed, T0);
    assert_eq!(types(&e.tick_at(&db, T0 + 30 * S)), vec!["alert.fired"]);
    let off = store_ev(&db, "node.offline", Some("server"), None, Severity::Error, T0);
    e.on_event_at(&db, &off, T0);
    drop(e);
    db.execute("UPDATE alert_conditions SET selector = 'event_state:health.failed|health.recovered' WHERE rule_id = 'health-failed'", []).unwrap();

    let mut e = AlertEngine::with_rules(&db, rules::defaults(), T0 + M, false).unwrap();
    let out = e.tick_at(&db, T0 + M);
    let r = only(&out, "alert.resolved");
    assert_eq!(r.len(), 1, "{:?}", types(&out));
    assert_eq!(r[0].correlationid.as_deref(), Some(fingerprint("health-failed", &labels).as_str()));
    assert_eq!(r[0].data["reason"], "rule_changed");
    assert_eq!(e.conds.len(), 1, "other rules keep their conditions across the upgrade");
}
