//! CLI against a stub hub (axum on an ephemeral port): events --follow resume and 410 handling,
//! --json shapes and exit codes, secret set from stdin, apply validation, config resolution.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_service-manager");
const TOKEN: &str = "tok-123";

#[derive(Default)]
struct Hub {
    /// (method, uri, authorization, idempotency-key, body)
    reqs: Vec<(String, String, String, String, Value)>,
    after2_calls: u32,
    latest: i64,
}

type S = Arc<Mutex<Hub>>;

fn ev(seq: i64) -> Value {
    json!({"specversion": "1.0", "id": format!("01J{seq:023}"), "source": "/service-manager/mini/launchd", "type": "service.crashed",
           "time": "2026-12-13T02:31:07.412Z", "seq": seq, "node": "mini", "service": "asr", "severity": "error", "trust": "system", "data": {}})
}

fn record(s: &S, method: &str, uri: &Uri, h: &HeaderMap, body: Value) -> bool {
    let auth = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let idem = h.get("idempotency-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    s.lock().unwrap().reqs.push((method.into(), uri.to_string(), auth.clone(), idem, body));
    auth == format!("Bearer {TOKEN}")
}

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad token"}))).into_response()
}

async fn events(State(s): State<S>, uri: Uri, h: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    if !record(&s, "GET", &uri, &h, Value::Null) {
        return unauthorized();
    }
    if q.get("limit").map(String::as_str) == Some("0") {
        let latest = s.lock().unwrap().latest;
        return Json(json!({"events": [], "seq": latest})).into_response();
    }
    let after: i64 = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    match after {
        0 => Json(json!({"events": [ev(1), ev(2)], "seq": 2})).into_response(),
        2 => {
            let n = {
                let mut g = s.lock().unwrap();
                g.after2_calls += 1;
                g.after2_calls
            };
            if n == 1 {
                (StatusCode::SERVICE_UNAVAILABLE, "restarting").into_response()
            } else {
                // A replayed page that overlaps what was already printed.
                Json(json!({"events": [ev(2), ev(3)], "seq": 3})).into_response()
            }
        }
        3 => {
            s.lock().unwrap().latest = 12;
            (StatusCode::GONE, Json(json!({"error": "cursor expired", "earliest_seq": 10}))).into_response()
        }
        12 => Json(json!({"events": [ev(13)], "seq": 13})).into_response(),
        _ => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Json(json!({"events": [], "seq": after})).into_response()
        }
    }
}

fn services_body() -> Value {
    json!({"services": [{"id": "asr", "node": "mini", "desired": "running", "runtime_state": "running", "health": "healthy", "restarts": 1, "pid": 42}]})
}

fn start_hub() -> (u16, S) {
    let state: S = Arc::new(Mutex::new(Hub { latest: 2, ..Default::default() }));
    let st = state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let app = Router::new()
                .route("/v1/events", get(events))
                .route(
                    "/v1/services",
                    get(|State(s): State<S>, uri: Uri, h: HeaderMap| async move {
                        if !record(&s, "GET", &uri, &h, Value::Null) {
                            return unauthorized();
                        }
                        Json(services_body()).into_response()
                    }),
                )
                .route(
                    "/v1/state",
                    get(|State(s): State<S>, uri: Uri, h: HeaderMap| async move {
                        if !record(&s, "GET", &uri, &h, Value::Null) {
                            return unauthorized();
                        }
                        let mut v = services_body();
                        v["nodes"] = json!([{"name": "mini", "connectivity": "online", "freshness": "fresh", "controller_version": "0.0.1"}]);
                        v["alerts"] = json!([]);
                        Json(v).into_response()
                    }),
                )
                .route(
                    "/v1/services/{id}/{op}",
                    post(|State(s): State<S>, uri: Uri, h: HeaderMap, AxPath((id, op)): AxPath<(String, String)>| async move {
                        if !record(&s, "POST", &uri, &h, Value::Null) {
                            return unauthorized();
                        }
                        if id == "nope" {
                            return (StatusCode::NOT_FOUND, Json(json!({"error": format!("unknown service {id}")}))).into_response();
                        }
                        Json(json!({"status": "ok", "op": op, "id": id})).into_response()
                    }),
                )
                .route(
                    "/v1/secrets/{id}/{name}",
                    post(|State(s): State<S>, uri: Uri, h: HeaderMap, Json(body): Json<Value>| async move {
                        if !record(&s, "POST", &uri, &h, body) {
                            return unauthorized();
                        }
                        Json(json!({"ok": true})).into_response()
                    }),
                )
                .route(
                    "/v1/apply",
                    post(|State(s): State<S>, uri: Uri, h: HeaderMap, Json(body): Json<Value>| async move {
                        if !record(&s, "POST", &uri, &h, body) {
                            return unauthorized();
                        }
                        Json(json!({"kind": "service", "id": "demo", "node": "mini", "dry_run": true, "changed": true, "created": true, "revision": null, "diff": []})).into_response()
                    }),
                )
                .with_state(st);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap().port()).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    (rx.recv().unwrap(), state)
}

struct Env {
    dir: PathBuf,
    hub: String,
}

impl Env {
    fn new(name: &str, port: u16) -> Env {
        let dir = std::env::temp_dir().join(format!("sm-ctl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Env { dir, hub: format!("http://127.0.0.1:{port}") }
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("SERVICE_MANAGER_STATE_DIR", &self.dir)
            .env("SERVICE_MANAGER_HUB", &self.hub)
            .env("SERVICE_MANAGER_TOKEN", TOKEN)
            .stdin(Stdio::null());
        c
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn events_follow_resumes_and_handles_410() {
    let (port, hub) = start_hub();
    let e = Env::new("follow", port);
    let mut child = e
        .cmd(&["events", "-f", "--after", "0", "--type", "service.*", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines() {
            if tx.send(l.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut lines = Vec::new();
    while lines.len() < 5 {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(l) => lines.push(serde_json::from_str::<Value>(&l).unwrap()),
            Err(_) => break,
        }
    }
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(lines.len(), 5, "got {lines:?}\nstderr: {err}");
    let seqs: Vec<Value> = lines.iter().map(|l| l.get("seq").cloned().unwrap_or(Value::Null)).collect();
    // 1, 2, then (after a 503 and a replayed page) 3 exactly once, the gap notice, then 13.
    assert_eq!(seqs, vec![json!(1), json!(2), json!(3), Value::Null, json!(13)], "{lines:?}");
    assert_eq!(lines[3]["notice"], "cursor_expired");
    assert_eq!(lines[3]["after"], 3);
    assert_eq!(lines[3]["earliest_seq"], 10);
    assert_eq!(lines[3]["resumed_after"], 12);
    assert_eq!(lines[0]["type"], "service.crashed");
    assert!(err.contains("retrying") && err.contains("reconnected") && err.contains("older than the hub's retention"), "{err}");
    let g = hub.lock().unwrap();
    let afters: Vec<&str> = g.reqs.iter().filter(|r| r.1.starts_with("/v1/events") && r.1.contains("after=")).map(|r| r.1.as_str()).collect();
    assert!(afters.iter().all(|u| u.contains("type=service.%2A")), "{afters:?}");
    assert!(afters.iter().filter(|u| u.contains("after=2&")).count() == 2, "{afters:?}");
    assert!(g.reqs.iter().all(|r| r.2 == format!("Bearer {TOKEN}")));
}

#[test]
fn json_shapes_and_exit_codes() {
    let (port, hub) = start_hub();
    let e = Env::new("json", port);
    let o = e.cmd(&["services", "--json"]).output().unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v, services_body());

    let o = e.cmd(&["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && text.contains("mini") && text.contains("online") && text.contains("asr") && text.contains("healthy"), "{text}");

    let o = e.cmd(&["restart", "asr", "--json"]).output().unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["op"], "restart");
    let g = hub.lock().unwrap();
    let r = g.reqs.iter().find(|r| r.1 == "/v1/services/asr/restart").unwrap();
    assert_eq!(r.3.len(), 26, "Idempotency-Key is a ULID");
    drop(g);

    // 404 → exit 1, JSON error on stdout with a next step.
    let o = e.cmd(&["restart", "nope", "--json"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["kind"], "failed");
    assert_eq!(v["error"]["status"], 404);
    assert!(v["error"]["message"].as_str().unwrap().contains("unknown service nope"));
    assert!(v["error"]["hint"].as_str().unwrap().contains("service-manager services"));

    // Wrong token → exit 1 with a hint about tokens.
    let o = e.cmd(&["services"]).env("SERVICE_MANAGER_TOKEN", "wrong").output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("hub token create"));

    // Usage → 2; unreachable → 3.
    assert_eq!(e.cmd(&["restart"]).output().unwrap().status.code(), Some(2));
    assert_eq!(e.cmd(&["frobnicate"]).output().unwrap().status.code(), Some(2));
    let dead = format!("http://127.0.0.1:{}", { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() });
    let o = e.cmd(&["state", "--json", "--hub", &dead]).output().unwrap();
    assert_eq!(o.status.code(), Some(3));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["error"]["kind"], "unreachable");
}

#[test]
fn secret_set_reads_stdin_only() {
    let (port, hub) = start_hub();
    let e = Env::new("secret", port);
    let mut child = e.cmd(&["secret", "set", "asr", "ASR_TOKEN", "--json"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"topsecret-value\n").unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(!out.contains("topsecret"), "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["bytes"], 15);
    let g = hub.lock().unwrap();
    let r = g.reqs.iter().find(|r| r.1 == "/v1/secrets/asr/ASR_TOKEN").unwrap();
    // base64("topsecret-value"), trailing newline stripped
    assert_eq!(r.4["value_b64"], "dG9wc2VjcmV0LXZhbHVl");
    let n = g.reqs.len();
    drop(g);
    // Empty stdin is rejected before anything is sent; the value is never an argument.
    let o = e.cmd(&["secret", "set", "asr", "ASR_TOKEN"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let o = e.cmd(&["secret", "set", "asr", "ASR_TOKEN", "topsecret"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(hub.lock().unwrap().reqs.len(), n);
}

#[test]
fn apply_validates_locally_then_sends() {
    let (port, hub) = start_hub();
    let e = Env::new("apply", port);
    let bad = e.dir.join("bad.toml");
    std::fs::write(&bad, "id = \"demo\"\nnode = \"mini\"\nruntime = \"launchd\"\n[exec]\nargv = []\n").unwrap();
    let o = e.cmd(&["apply", "-f", bad.to_str().unwrap()]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("argv is empty"));
    assert!(hub.lock().unwrap().reqs.is_empty(), "nothing sent for an invalid declaration");

    let good = e.dir.join("demo.json");
    std::fs::write(&good, r#"{"id":"demo","node":"mini","runtime":"launchd","exec":{"argv":["/bin/sleep","60"]},"health":[{"kind":"tcp","target":"127.0.0.1:9"}]}"#).unwrap();
    let o = e.cmd(&["apply", "-f", good.to_str().unwrap(), "--dry-run"]).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && text.contains("would apply 1 service(s)") && text.contains("created"), "{text}");
    let g = hub.lock().unwrap();
    let r = g.reqs.iter().find(|r| r.1.starts_with("/v1/apply")).unwrap();
    assert_eq!(r.1, "/v1/apply?dry_run=1");
    assert_eq!(r.4["id"], "demo");
    assert_eq!(r.4["health"][0]["expect"], "200-399");
}

#[test]
fn config_file_and_token_file() {
    let (port, _hub) = start_hub();
    let e = Env::new("config", port);
    std::fs::write(e.dir.join("cli.toml"), format!("hub = \"{}\"\n", e.hub)).unwrap();
    let tok = e.dir.join("cli-token");
    std::fs::write(&tok, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o644)).unwrap();
    let run = || e.cmd(&["services", "--json"]).env_remove("SERVICE_MANAGER_HUB").env_remove("SERVICE_MANAGER_TOKEN").output().unwrap();
    let o = run();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stdout).contains("chmod 600"));
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let o = run();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    let o = e.cmd(&["services"]).env_remove("SERVICE_MANAGER_HUB").env("SERVICE_MANAGER_STATE_DIR", e.dir.join("empty")).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no hub configured"));
}
