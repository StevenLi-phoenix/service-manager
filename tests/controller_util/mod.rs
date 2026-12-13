//! Test harness for `service-manager controller`: a fake hub (axum on an ephemeral port, its own
//! thread and runtime) that records hellos, pushes and results and serves queued commands, and
//! an controller process with a temporary state directory.
#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::{get, post};
use serde_json::{Value, json};

pub const BIN: &str = env!("CARGO_BIN_EXE_service-manager");

#[derive(Default)]
pub struct HubState {
    pub hellos: Vec<Value>,
    pub pushes: Vec<Value>,
    pub results: Vec<Value>,
    pub commands: Vec<Value>,
    pub auth: Vec<String>,
    /// Answer the next push that has frames with need_schema (not acked).
    pub need_schema_once: bool,
}

pub struct FakeHub {
    pub url: String,
    pub st: Arc<Mutex<HubState>>,
}

type S = State<Arc<Mutex<HubState>>>;

async fn hello(State(s): S, h: axum::http::HeaderMap, Json(b): Json<Value>) -> Json<Value> {
    let mut g = s.lock().unwrap();
    g.auth.push(h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
    g.hellos.push(b);
    Json(json!({"accepted": true, "hub_time_ms": now_ms(), "spec_revision": 0}))
}

async fn push(State(s): S, Json(b): Json<Value>) -> Json<Value> {
    let batch = b["batch"].as_u64().unwrap_or(0);
    let mut g = s.lock().unwrap();
    // hub-core convention: an unknown schema → need_schema=[hash], acked_batch = batch - 1.
    let hash = b["frames"].as_array().and_then(|f| f.first()).map(|f| f["schema_hash"].clone());
    if g.need_schema_once {
        if let Some(h) = hash {
            g.need_schema_once = false;
            g.pushes.push(b);
            return Json(json!({"acked_batch": batch - 1, "need_schema": [h]}));
        }
    }
    g.pushes.push(b);
    Json(json!({"acked_batch": batch, "need_schema": []}))
}

async fn commands(State(s): S, Query(q): Query<std::collections::HashMap<String, String>>) -> Json<Value> {
    let after: i64 = q.get("after").and_then(|v| v.parse().ok()).unwrap_or(0);
    // Short long-poll: answer as soon as something is queued, else after 1 s.
    for _ in 0..20 {
        let v: Vec<Value> = s.lock().unwrap().commands.iter().filter(|c| c["id"].as_i64().unwrap_or(0) > after).cloned().collect();
        if !v.is_empty() {
            return Json(Value::Array(v));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Json(json!([]))
}

async fn results(State(s): S, Json(b): Json<Value>) -> Json<Value> {
    s.lock().unwrap().results.push(b);
    Json(json!({}))
}

async fn specs() -> Json<Value> {
    Json(json!({"revision": 0, "specs": []}))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

impl FakeHub {
    pub fn start() -> FakeHub {
        FakeHub::start_on(0)
    }

    pub fn start_on(port: u16) -> FakeHub {
        let st = Arc::new(Mutex::new(HubState::default()));
        let l = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        l.set_nonblocking(true).unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let st2 = st.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let app = Router::new()
                    .route("/v1/controller/hello", post(hello))
                    .route("/v1/controller/push", post(push))
                    .route("/v1/controller/commands", get(commands))
                    .route("/v1/controller/results", post(results))
                    .route("/v1/specs", get(specs))
                    .with_state(st2);
                let l = tokio::net::TcpListener::from_std(l).unwrap();
                axum::serve(l, app).await.unwrap();
            });
        });
        FakeHub { url, st }
    }

    /// Queues a command (expires in 5 min unless `expires_at_ms` is in `body`).
    pub fn command(&self, id: i64, body: Value) {
        let exp = body.get("expires_at_ms").and_then(|v| v.as_i64()).unwrap_or(now_ms() + 300_000);
        let mut b = body;
        if let Value::Object(m) = &mut b {
            m.remove("expires_at_ms");
        }
        self.st.lock().unwrap().commands.push(json!({"id": id, "expires_at_ms": exp, "operation": format!("op-{id}"), "body": b}));
    }

    pub fn result(&self, id: i64, timeout: Duration) -> Value {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if let Some(r) = self.st.lock().unwrap().results.iter().find(|r| r["id"] == id) {
                return r.clone();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no result for command {id} within {timeout:?}");
    }

    /// All events pushed so far.
    pub fn events(&self) -> Vec<Value> {
        self.st.lock().unwrap().pushes.iter().flat_map(|p| p["events"].as_array().cloned().unwrap_or_default()).collect()
    }

    pub fn wait_event(&self, ty: &str, service: &str, timeout: Duration) -> Value {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if let Some(e) = self.events().into_iter().find(|e| e["type"] == ty && e["service"] == service) {
                return e;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no {ty} event for {service} within {timeout:?}; events: {:#?}", self.events().iter().map(|e| (e["type"].clone(), e["service"].clone())).collect::<Vec<_>>());
    }

    pub fn wait_pushes(&self, n: usize, timeout: Duration) {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if self.st.lock().unwrap().pushes.len() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("fewer than {n} pushes within {timeout:?}");
    }

    /// Waits for the first live (non-replay) push; spooled replays come first and their number
    /// depends on how long the hub was down.
    pub fn wait_live_push(&self, timeout: Duration) {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if self.st.lock().unwrap().pushes.iter().any(|p| p["replay"] == false) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no live push within {timeout:?}");
    }
}

pub struct Controller {
    pub child: Option<Child>,
    pub dir: PathBuf,
}

pub fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

pub fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

impl Controller {
    /// Prepares `<dir>/state` with controller.toml (`extra` appended) and a 0600 token.
    pub fn prepare(name: &str, hub: &str, extra: &str) -> Controller {
        let dir = std::env::temp_dir().join(format!("sm-controller-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        mkdir(&dir.join("state"));
        let toml = format!(
            "node = \"test\"\nhub = \"{hub}\"\ncollect_interval_s = 1\nlogs_dir = \"{}\"\nlaunch_agents_dir = \"{}\"\n{extra}",
            dir.join("logs").display(),
            dir.join("LaunchAgents").display()
        );
        std::fs::write(dir.join("state/controller.toml"), toml).unwrap();
        let tok = dir.join("state/token");
        std::fs::write(&tok, "test-token\n").unwrap();
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        Controller { child: None, dir }
    }

    pub fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.args(["controller", "--state"]).arg(self.state()).env("SERVICE_MANAGER_LOG", "debug");
        c
    }

    pub fn spawn(&mut self) {
        let log = std::fs::File::create(self.dir.join("controller.log")).unwrap();
        self.child = Some(self.cmd().stdout(Stdio::null()).stderr(log).spawn().unwrap());
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("controller.log")).unwrap_or_default()
    }

    pub fn stop(&mut self) -> Option<std::process::ExitStatus> {
        let mut c = self.child.take()?;
        unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            if let Ok(Some(st)) = c.try_wait() {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = c.kill();
        c.wait().ok()
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        } else {
            eprintln!("controller log kept at {}", self.dir.join("controller.log").display());
        }
    }
}
