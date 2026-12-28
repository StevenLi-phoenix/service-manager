//! End-to-end tests of `service-manager hub`: each test starts a hub on an ephemeral port with a
//! temporary data directory and talks HTTP to it.

mod hub_util;

use std::time::{Duration, Instant};

use hub_util::*;
use serde_json::{Value, json};

fn event_ids(r: &Resp) -> Vec<String> {
    r.body["events"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn hello_push_longpoll_dedup_and_query() {
    let hub = Hub::start("push");
    let admin = hub.token(&["admin"]);
    let controller = hub.token(&["node:n1"]);

    // Protocol mismatch is rejected with a reason.
    let r = hub.req("POST", "/v1/controller/hello", Some(&controller), Some(&hello("n1", 99)));
    assert_eq!(r.status, 409, "{}", r.raw);
    assert_eq!(r.body["accepted"], false);
    assert!(r.body["reason"].as_str().unwrap().contains("protocol"));

    let r = hub.hello(&controller, "n1");
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!(r.body["accepted"], true);
    assert_eq!(r.body["spec_revision"], 0);
    let r = hub.req("GET", "/v1/events?type=node", Some(&admin), None);
    let types: Vec<&str> = r.body["events"].as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, vec!["node.protocol_mismatch", "node.online"]);
    let head = r.body["head"].as_i64().unwrap();

    // Long-poll wakes as soon as a push stores an event.
    let port_hub = &hub;
    let t0 = Instant::now();
    let polled = std::thread::scope(|s| {
        let poll = s.spawn(|| port_hub.req("GET", &format!("/v1/events?after={head}&wait=10"), Some(&admin), None));
        std::thread::sleep(Duration::from_millis(300));
        let now = now_ms();
        let p = push("n1", 1, vec![frame(now - 10_000, 7, true, Some(0.25)), frame(now, 7, false, Some(0.5))], vec![event("E1", "service.crashed", None, now)], false);
        let r = port_hub.req("POST", "/v1/controller/push", Some(&controller), Some(&p));
        assert_eq!(r.status, 200, "{}", r.raw);
        assert_eq!(r.body["acked_batch"], 1);
        assert_eq!(r.body["need_schema"], json!([]));
        poll.join().unwrap()
    });
    let waited = t0.elapsed();
    assert_eq!(polled.status, 200);
    assert_eq!(event_ids(&polled), vec!["E1"]);
    assert!(waited >= Duration::from_millis(250) && waited < Duration::from_secs(5), "long-poll took {waited:?}");
    assert_eq!(polled.body["events"][0]["node"], "n1");
    let e1_seq = polled.body["events"][0]["seq"].as_i64().unwrap();
    assert_eq!(polled.body["next"], e1_seq);

    // Replaying the same batch stores nothing twice.
    let frames_ts: Vec<i64> = (0..2).map(|i| now_ms() - 20_000 + i).collect();
    let replay = push("n1", 2, vec![frame(frames_ts[0], 7, false, Some(0.75))], vec![event("E1", "service.crashed", None, now_ms())], true);
    for _ in 0..2 {
        let r = hub.req("POST", "/v1/controller/push", Some(&controller), Some(&replay));
        assert_eq!(r.body["acked_batch"], 2);
    }
    let r = hub.req("GET", &format!("/v1/events?after={head}"), Some(&admin), None);
    assert_eq!(event_ids(&r), vec!["E1"]);

    // Unknown schema without columns: hub asks for it and does not ack the batch.
    let r = hub.req("POST", "/v1/controller/push", Some(&controller), Some(&push("n1", 3, vec![frame(now_ms(), 99, false, Some(0.1))], vec![], false)));
    assert_eq!(r.body["need_schema"], json!([99]));
    assert_eq!(r.body["acked_batch"], 2);

    // An event claiming another node is dropped.
    let r = hub.req("POST", "/v1/controller/push", Some(&controller), Some(&push("n1", 4, vec![], vec![event("E2", "service.crashed", Some("n2"), now_ms())], false)));
    assert_eq!(r.body["acked_batch"], 4);
    let r = hub.req("GET", "/v1/events?after=0&type=service.*", Some(&admin), None);
    assert_eq!(event_ids(&r), vec!["E1"]);

    // Metrics: three distinct frames (live, live, replayed), each once, from the unflushed buffer.
    let r = hub.req("GET", "/v1/metrics/query?node=n1&series=node.cpu.utilization&from=-1h", Some(&admin), None);
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!(r.body["resolution"], "raw");
    let vals: Vec<f64> = r.body["points"].as_array().unwrap().iter().map(|p| p[1].as_f64().unwrap()).collect();
    assert_eq!(vals, vec![0.75, 0.25, 0.5]);
    let r = hub.req("GET", "/v1/metrics/query?node=n1&metric=fs.used&labels=mount%3D%2F&from=-1h", Some(&admin), None);
    assert_eq!(r.body["series"], "fs.used|mount=/");
    assert_eq!(r.body["points"].as_array().unwrap().len(), 3);
    let r = hub.req("GET", "/v1/metrics/catalog?node=n1", Some(&admin), None);
    assert_eq!(r.body[0]["series"].as_array().unwrap().len(), 2, "{}", r.raw);
    assert_eq!(r.body[0]["capabilities"][0]["metric"], "node.gpu");

    // A step whose ms width would overflow is a 400, not a panic that takes the hub down.
    for step in ["2305843009213693952", "9223372036854775807", "400000000"] {
        let r = hub.req("GET", &format!("/v1/metrics/query?node=n1&series=node.cpu.utilization&from=-1h&step={step}"), Some(&admin), None);
        assert_eq!(r.status, 400, "step={step}: {}", r.raw);
    }
    let r = hub.req("GET", "/v1/metrics/query?node=n1&series=node.cpu.utilization&from=-1h&step=3600", Some(&admin), None);
    assert_eq!(r.status, 200, "{}", r.raw);
    assert!(!r.body["points"].as_array().unwrap().is_empty(), "{}", r.raw);

    // State: node online and fresh, the observed service, the source.
    let r = hub.req("GET", "/v1/state", Some(&admin), None);
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!(r.body["nodes"][0]["name"], "n1");
    assert_eq!(r.body["nodes"][0]["state"], "online");
    assert_eq!(r.body["nodes"][0]["fresh"], true);
    let svc = &r.body["services"][0];
    assert_eq!((svc["id"].as_str(), svc["runtime_state"].as_str(), svc["declared"].as_bool()), (Some("svc"), Some("running"), Some(false)));
    assert_eq!(r.body["sources"][0]["id"], "cert-mail");

    // Frames survive a restart (flushed on SIGTERM) and are still deduplicated afterwards.
    let mut hub = hub;
    hub.restart();
    let r = hub.req("GET", "/v1/metrics/query?node=n1&series=node.cpu.utilization&from=-1h", Some(&admin), None);
    assert_eq!(r.body["points"].as_array().unwrap().len(), 3, "{}", r.raw);
    let r = hub.req("POST", "/v1/controller/push", Some(&controller), Some(&replay));
    assert_eq!(r.body["acked_batch"], 2, "{}", r.raw);
    let r = hub.req("GET", "/v1/metrics/query?node=n1&series=node.cpu.utilization&from=-1h", Some(&admin), None);
    assert_eq!(r.body["points"].as_array().unwrap().len(), 3);
}

#[test]
fn cursor_older_than_retention_is_410() {
    let mut hub = Hub::start("gone");
    let admin = hub.token(&["admin"]);
    let ing = hub.token(&["ingest:test"]);
    let old = now_ms() - 40 * 86_400_000;
    let batch = json!([
        {"type": "external.test.old", "id": "a", "time": rfc3339(old)},
        {"type": "external.test.old", "id": "b", "time": rfc3339(old + 1)},
        {"type": "external.test.new", "id": "c"},
    ]);
    let r = hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&batch));
    assert_eq!(r.status, 202, "{}", r.raw);
    assert_eq!(r.body["accepted"], 3);
    // Retention runs once at start-up.
    hub.restart();
    let t0 = Instant::now();
    let mut r = hub.req("GET", "/v1/events?after=0", Some(&admin), None);
    while r.status != 410 && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
        r = hub.req("GET", "/v1/events?after=0", Some(&admin), None);
    }
    assert_eq!(r.status, 410, "{}", r.raw);
    assert_eq!(r.body["earliest_seq"], 3);
    let r = hub.req("GET", "/v1/events?after=2", Some(&admin), None);
    assert_eq!(r.status, 200);
    assert_eq!(r.body["events"][0]["type"], "external.test.new");
    assert_eq!(r.body["events"][0]["trust"], "external");
    // SSE refuses a stale Last-Event-ID too.
    let r = hub.req_h("GET", "/v1/events/stream", Some(&admin), None, &[("Last-Event-ID", "1")]);
    assert_eq!(r.status, 410);
}

#[test]
fn sse_resumes_from_last_event_id() {
    let hub = Hub::start("sse");
    let admin = hub.token(&["admin"]);
    let ing = hub.token(&["ingest:test"]);
    for i in 0..3 {
        let r = hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&json!({"type": "external.test.tick", "id": format!("t{i}"), "data": {"i": i}})));
        assert_eq!(r.body["accepted"], 1);
    }
    let ids = sse_ids(hub.port, "/v1/events/stream?type=external.*", &admin, Some(1), 3, Duration::from_secs(10), || {
        let r = hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&json!({"type": "external.test.tick", "id": "t3"})));
        assert_eq!(r.body["accepted"], 1);
    });
    assert_eq!(ids, vec![2, 3, 4]);
    // Untrusted content is kept under data.untrusted.
    let r = hub.req("GET", "/v1/events?after=0&limit=1", Some(&admin), None);
    assert_eq!(r.body["events"][0]["data"]["untrusted"]["data"]["i"], 0);
}

#[test]
fn command_roundtrip_idempotency_and_apply() {
    let hub = Hub::start("cmd");
    let admin = hub.token(&["admin"]);
    let controller = hub.token(&["node:n1"]);
    assert_eq!(hub.hello(&controller, "n1").status, 200);

    // apply: dry run shows the diff and stores nothing.
    let spec = service_spec("svc", "n1", "/bin/sleep");
    let r = hub.req("POST", "/v1/apply?dry_run=1", Some(&admin), Some(&spec));
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!((r.body["changed"].as_bool(), r.body["created"].as_bool()), (Some(true), Some(true)));
    assert!(!r.body["diff"].as_array().unwrap().is_empty());
    assert_eq!(hub.req("GET", "/v1/specs", Some(&admin), None).body["specs"], json!([]));
    let bad = json!({ "id": "svc", "node": "n1", "runtime": "launchd", "exec": { "argv": [] } });
    assert_eq!(hub.req("POST", "/v1/apply", Some(&admin), Some(&bad)).status, 422);

    let r = hub.req("POST", "/v1/apply", Some(&admin), Some(&spec));
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!(r.body["revision"], 1);
    let r = hub.req("POST", "/v1/apply?dry_run=1", Some(&admin), Some(&service_spec("svc", "n1", "/bin/cat")));
    assert_eq!(r.body["diff"][0]["path"], "exec.argv");
    assert_eq!(r.body["current_revision"], 1);
    let r = hub.req("POST", "/v1/apply", Some(&admin), Some(&spec));
    assert_eq!(r.body["changed"], false, "re-applying the same declaration is a no-op");
    assert_eq!(hub.hello(&controller, "n1").body["spec_revision"], 1);
    let r = hub.req("GET", "/v1/specs", Some(&controller), None);
    assert_eq!(r.body["specs"][0]["id"], "svc", "controllers read their own node's specs: {}", r.raw);

    let r = hub.req("GET", "/v1/controller/commands?after=0&wait=5", Some(&controller), None);
    let cmds = r.body.as_array().unwrap().clone();
    assert_eq!(cmds.len(), 1, "{}", r.raw);
    assert_eq!(cmds[0]["body"]["kind"], "apply_service");
    assert_eq!(cmds[0]["body"]["revision"], 1);
    let apply_id = cmds[0]["id"].as_i64().unwrap();

    // restart → controller long-poll wakes → result → the API call returns it.
    let restart = |key: &str, body: Option<&Value>| hub.req_h("POST", "/v1/services/svc/restart?wait=10", Some(&admin), body, &[("Idempotency-Key", key)]);
    let (api, cmd_id) = std::thread::scope(|s| {
        let api = s.spawn(|| restart("k1", None));
        let t0 = Instant::now();
        let r = hub.req("GET", &format!("/v1/controller/commands?after={apply_id}&wait=10"), Some(&controller), None);
        assert!(t0.elapsed() < Duration::from_secs(5));
        let c = &r.body[0];
        assert_eq!(c["body"], json!({"kind": "restart", "id": "svc"}), "{}", r.raw);
        assert_eq!(c["operation"], "k1");
        let id = c["id"].as_i64().unwrap();
        let res = json!({"id": id, "status": "ok", "message": "restarted", "output": {"pid": 77}});
        assert_eq!(hub.req("POST", "/v1/controller/results", Some(&controller), Some(&res)).status, 200);
        (api.join().unwrap(), id)
    });
    assert_eq!(api.status, 200, "{}", api.raw);
    assert_eq!((api.body["status"].as_str(), api.body["command_id"].as_i64()), (Some("ok"), Some(cmd_id)));
    assert_eq!(api.body["output"]["pid"], 77);

    // Same key: same answer, no new command. Same key, other request: 422.
    let again = restart("k1", None);
    assert_eq!(again.body, api.body);
    assert_eq!(again.headers.get("idempotent-replayed").map(String::as_str), Some("true"));
    let r = hub.req("GET", &format!("/v1/controller/commands?after={cmd_id}&wait=0"), Some(&controller), None);
    assert_eq!(r.body, json!([]));
    assert_eq!(restart("k1", Some(&json!({"x": 1}))).status, 422);

    // Audit trail carries the operation id.
    let r = hub.req("GET", "/v1/events?after=0&type=operation.*", Some(&admin), None);
    let ops: Vec<(String, String)> = r.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["type"].as_str().unwrap().to_string(), e["correlationid"].as_str().unwrap_or("").to_string()))
        .collect();
    assert_eq!(ops, vec![("operation.requested".into(), "k1".into()), ("operation.completed".into(), "k1".into())]);

    // No answer within `wait`: 202 pending; a retry with the key picks up the late result.
    let r = hub.req_h("POST", "/v1/services/svc/stop?wait=0", Some(&admin), None, &[("Idempotency-Key", "k2")]);
    assert_eq!(r.status, 202, "{}", r.raw);
    let stop_id = r.body["command_id"].as_i64().unwrap();
    let res = json!({"id": stop_id, "status": "rejected", "message": "drain check failed"});
    assert_eq!(hub.req("POST", "/v1/controller/results", Some(&controller), Some(&res)).status, 200);
    let r = hub.req_h("POST", "/v1/services/svc/stop?wait=0", Some(&admin), None, &[("Idempotency-Key", "k2")]);
    assert_eq!(r.status, 409, "{}", r.raw);
    assert_eq!(r.body["status"], "rejected");

    // Secrets are forwarded but never stored.
    let r = hub.raw_req("POST", "/v1/secrets/svc/API_KEY?wait=0", Some(&admin), b"s3cr3t-value", "application/octet-stream", &[]).unwrap();
    assert_eq!(r.status, 202, "{}", r.raw);
    let r = hub.req("GET", &format!("/v1/controller/commands?after={stop_id}&wait=0"), Some(&controller), None);
    assert_eq!(r.body[0]["body"]["kind"], "secret_set");
    assert_eq!(r.body[0]["body"]["value_b64"], "czNjcjN0LXZhbHVl");
    let db = std::fs::read(hub.dir.join("data/hub.db")).unwrap_or_default();
    let wal = std::fs::read(hub.dir.join("data/hub.db-wal")).unwrap_or_default();
    for blob in [&db, &wal] {
        let s = String::from_utf8_lossy(blob);
        assert!(!s.contains("czNjcjN0LXZhbHVl") && !s.contains("s3cr3t-value"), "secret value reached hub.db");
    }
    assert!(!hub.log().contains("s3cr3t"));

    // Delete: tombstone + remove command.
    let r = hub.req("DELETE", "/v1/services/svc", Some(&admin), None);
    assert_eq!(r.status, 200, "{}", r.raw);
    assert_eq!(r.body["revision"], 2);
    let r = hub.req("GET", "/v1/specs?kind=service&id=svc&history=1", Some(&admin), None);
    assert_eq!(r.body["specs"].as_array().unwrap().len(), 2);
}

#[test]
fn scopes_are_enforced() {
    let hub = Hub::start("scopes");
    let admin = hub.token(&["admin"]);
    let reader = hub.token(&["read"]);
    let controller = hub.token(&["node:n1"]);
    let other = hub.token(&["node:n2"]);
    let ing = hub.token(&["ingest:foo"]);
    let op = hub.token(&["operate:other-svc"]);
    assert_eq!(hub.hello(&controller, "n1").status, 200);
    assert_eq!(hub.req("POST", "/v1/apply", Some(&admin), Some(&service_spec("svc", "n1", "/bin/sleep"))).status, 200);

    assert_eq!(hub.req("GET", "/v1/state", None, None).status, 401);
    assert_eq!(hub.req("GET", "/v1/state", Some("smt_nope"), None).status, 401);
    assert_eq!(hub.req("GET", "/v1/state", Some(&controller), None).status, 403);
    assert_eq!(hub.req("GET", "/v1/state", Some(&reader), None).status, 200);
    assert_eq!(hub.req("POST", "/v1/services/svc/restart?wait=0", Some(&reader), None).status, 403);
    assert_eq!(hub.req("POST", "/v1/services/svc/restart?wait=0", Some(&op), None).status, 403);
    assert_eq!(hub.req("POST", "/v1/apply", Some(&reader), Some(&service_spec("svc", "n1", "/bin/cat"))).status, 403);
    assert_eq!(hub.hello(&other, "n1").status, 403);
    assert_eq!(hub.req("POST", "/v1/controller/push", Some(&other), Some(&push("n1", 1, vec![], vec![], false))).status, 403);
    assert_eq!(hub.req("GET", "/v1/controller/commands?node=n1&wait=0", Some(&other), None).status, 403);
    let cmd = hub.req("GET", "/v1/controller/commands?wait=0", Some(&controller), None).body[0]["id"].as_i64().unwrap();
    let res = json!({"id": cmd, "status": "ok"});
    assert_eq!(hub.req("POST", "/v1/controller/results", Some(&other), Some(&res)).status, 403);
    assert_eq!(hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&json!({"type": "external.bar.x"}))).status, 403);
    assert_eq!(hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&json!({"type": "service.crashed"}))).status, 400);
    assert_eq!(hub.req("POST", "/v1/ingest/events", Some(&ing), Some(&json!({"type": "external.foo.x"}))).status, 202);
    assert_eq!(hub.req("POST", "/v1/secrets/svc/K", Some(&reader), Some(&json!({"value": "x"}))).status, 403);

    // Revocation takes effect immediately.
    let out = std::process::Command::new(BIN).args(["hub", "token", "list", "--json", "--data"]).arg(hub.dir.join("data")).output().unwrap();
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let reader_id = list.as_array().unwrap().iter().find(|t| t["scopes"] == json!(["read"])).unwrap()["id"].as_str().unwrap().to_string();
    let st = std::process::Command::new(BIN).args(["hub", "token", "revoke", &reader_id, "--data"]).arg(hub.dir.join("data")).env("SERVICE_MANAGER_LOG", "error").status().unwrap();
    assert!(st.success());
    assert_eq!(hub.req("GET", "/v1/state", Some(&reader), None).status, 401);
    // Unknown scopes are refused at creation.
    let st = std::process::Command::new(BIN).args(["hub", "token", "create", "--scope", "root", "--data"]).arg(hub.dir.join("data")).output().unwrap();
    assert!(!st.status.success());
}

#[test]
fn escalate_accepts_the_ams_warn_payload() {
    let hub = Hub::start("warn");
    let admin = hub.token(&["admin"]);
    let warn = hub.token(&["ingest:warn"]);
    let body = json!({"kind": "warn.phm.nginx.error", "key": "phm-nginx-1", "subject": "phm", "title": "nginx restarted 3 times", "text": "log\u{1b}[31m tail", "occurredAt": now_ms()});
    let r = hub.req("POST", "/escalate", Some(&warn), Some(&body));
    assert_eq!((r.status, r.body["outcome"].as_str()), (202, Some("accepted")), "{}", r.raw);
    let r = hub.req("POST", "/escalate", Some(&warn), Some(&body));
    assert_eq!(r.body["outcome"], "duplicate");
    assert_eq!(hub.req("POST", "/escalate", Some(&warn), Some(&json!({"kind": "warn.x"}))).status, 400);
    assert_eq!(hub.req("POST", "/escalate", Some(&hub.token(&["read"])), Some(&body)).status, 403);
    let r = hub.req("GET", "/v1/events?after=0&type=external.warn", Some(&admin), None);
    let e = &r.body["events"][0];
    assert_eq!((e["severity"].as_str(), e["trust"].as_str()), (Some("error"), Some("external")));
    assert_eq!(e["data"]["origin"], "phm.nginx");
    assert_eq!(e["data"]["untrusted"]["title"], "nginx restarted 3 times");
    assert_eq!(e["data"]["untrusted"]["text"], "log[31m tail");
}

#[test]
fn command_result_of_logs_needs_the_logs_scope() {
    let hub = Hub::start("cmdscope");
    let ctl = hub.token(&["node:n1"]);
    let logs = hub.token(&["logs"]);
    let read = hub.token(&["read"]);
    assert_eq!(hub.hello(&ctl, "n1").status, 200);
    let r = hub.req("POST", "/v1/controller/push", Some(&ctl), Some(&push("n1", 1, vec![], vec![], false)));
    assert_eq!(r.status, 200, "{}", r.raw);
    let r = hub.req("GET", "/v1/services/svc/logs?wait=0", Some(&logs), None);
    let cid = r.body["command_id"].as_i64().unwrap_or_else(|| panic!("{}", r.raw));
    let res = json!({"id": cid, "status": "ok", "output": {"lines": ["PRIVATE_LOG_LINE"]}});
    assert_eq!(hub.req("POST", "/v1/controller/results", Some(&ctl), Some(&res)).status, 200);

    let r = hub.req("GET", &format!("/v1/commands/{cid}"), Some(&read), None);
    assert_eq!(r.status, 403, "{}", r.raw);
    assert!(!r.raw.contains("PRIVATE_LOG_LINE"));
    let r = hub.req("GET", &format!("/v1/commands/{cid}"), Some(&logs), None);
    assert_eq!(r.status, 200, "{}", r.raw);
    assert!(r.raw.contains("PRIVATE_LOG_LINE"));
}

#[test]
fn listener_that_fails_at_start_is_retried() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let late = held.local_addr().unwrap();
    let mut h = Hub::start_listening("listen-retry", &[&late.to_string()]);
    assert!(h.log().contains(&format!("bind {late}:")), "{}", h.log());
    drop(held);
    let t0 = std::time::Instant::now();
    while std::net::TcpStream::connect(late).is_err() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(15), "never bound; log:\n{}", h.log());
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(h.req("GET", "/healthz", None, None).status, 200);
    h.stop();
}

#[test]
fn stops_cleanly_while_a_listener_is_pending() {
    // TEST-NET-1: not an address of this machine.
    let mut h = Hub::start_listening("listen-pending", &["192.0.2.1:8790"]);
    assert_eq!(h.stop_code(), Some(0), "{}", h.log());
}
