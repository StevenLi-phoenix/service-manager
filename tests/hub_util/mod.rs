//! Test harness for `service-manager hub`: a hub process on an ephemeral port with a temp data
//! dir, a tiny blocking HTTP/1.1 client, and builders for controller payloads.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const BIN: &str = env!("CARGO_BIN_EXE_service-manager");

pub struct Hub {
    child: Option<Child>,
    pub port: u16,
    pub dir: PathBuf,
    /// Listen addresses besides 127.0.0.1:<port>.
    extra: Vec<String>,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

pub struct Resp {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Value,
    pub raw: String,
}

impl Hub {
    pub fn start(name: &str) -> Hub {
        Hub::start_listening(name, &[])
    }

    /// Like `start`, with more `--listen` addresses.
    pub fn start_listening(name: &str, extra: &[&str]) -> Hub {
        let dir = std::env::temp_dir().join(format!("sm-hub-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = Hub { child: None, port: 0, dir, extra: extra.iter().map(|s| s.to_string()).collect() };
        h.spawn();
        h
    }

    fn spawn(&mut self) {
        self.port = free_port();
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("hub.log")).unwrap();
        let child = Command::new(BIN)
            .args(["hub", "--listen", &format!("127.0.0.1:{}", self.port), "--data"])
            .arg(self.dir.join("data"))
            .args(self.extra.iter().flat_map(|a| ["--listen", a.as_str()]))
            .env("SERVICE_MANAGER_LOG", "debug")
            .env("SERVICE_MANAGER_STATE_DIR", self.dir.join("state"))
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.child = Some(child);
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            if let Ok(r) = self.try_req("GET", "/healthz", None, None, &[])
                && r.status == 200
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("hub did not come up; log:\n{}", self.log());
    }

    /// SIGTERM, wait, start again on a new port with the same data dir.
    pub fn restart(&mut self) {
        self.stop();
        self.spawn();
    }

    pub fn stop(&mut self) {
        self.stop_code();
    }

    /// SIGTERM and the exit code; None when it did not exit within 10 s (it is killed then) or was not running.
    pub fn stop_code(&mut self) -> Option<i32> {
        let mut c = self.child.take()?;
        unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            if let Some(st) = c.try_wait().unwrap() {
                return st.code();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = c.kill();
        let _ = c.wait();
        None
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("hub.log")).unwrap_or_default()
    }

    pub fn token(&self, scopes: &[&str]) -> String {
        let mut cmd = Command::new(BIN);
        cmd.args(["hub", "token", "create", "--data"]).arg(self.dir.join("data"));
        for s in scopes {
            cmd.args(["--scope", s]);
        }
        let out = cmd.env("SERVICE_MANAGER_LOG", "error").output().unwrap();
        assert!(out.status.success(), "token create failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    pub fn try_req(&self, method: &str, path: &str, token: Option<&str>, body: Option<&Value>, headers: &[(&str, &str)]) -> std::io::Result<Resp> {
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        self.raw_req(method, path, token, payload.as_bytes(), "application/json", headers)
    }

    pub fn raw_req(&self, method: &str, path: &str, token: Option<&str>, payload: &[u8], ctype: &str, headers: &[(&str, &str)]) -> std::io::Result<Resp> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port))?;
        s.set_read_timeout(Some(Duration::from_secs(90)))?;
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n", payload.len());
        if !payload.is_empty() {
            req.push_str(&format!("Content-Type: {ctype}\r\n"));
        }
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes())?;
        s.write_all(payload)?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf)?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let status: u16 = lines.next().unwrap_or("").split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0);
        let headers: HashMap<String, String> =
            lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let body_text = if headers.get("transfer-encoding").is_some_and(|v| v.contains("chunked")) { dechunk(rest) } else { rest.to_string() };
        let body = serde_json::from_str(&body_text).unwrap_or(Value::Null);
        Ok(Resp { status, headers, body, raw: body_text })
    }

    pub fn req(&self, method: &str, path: &str, token: Option<&str>, body: Option<&Value>) -> Resp {
        self.try_req(method, path, token, body, &[]).unwrap()
    }

    pub fn req_h(&self, method: &str, path: &str, token: Option<&str>, body: Option<&Value>, headers: &[(&str, &str)]) -> Resp {
        self.try_req(method, path, token, body, headers).unwrap()
    }

    pub fn hello(&self, token: &str, node: &str) -> Resp {
        self.req("POST", "/v1/controller/hello", Some(token), Some(&hello(node, 1)))
    }

    pub fn head_seq(&self, admin: &str) -> i64 {
        self.req("GET", "/v1/events?limit=1", Some(admin), None).body["head"].as_i64().unwrap()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn dechunk(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((size, after)) = rest.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || after.len() < n {
            break;
        }
        out.push_str(&after[..n]);
        rest = after[n..].trim_start_matches("\r\n");
    }
    out
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

pub fn rfc3339(ms: i64) -> String {
    // Enough for tests: format via the binary's convention (UTC, millis).
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", sod / 3600, (sod % 3600) / 60, sod % 60, ms.rem_euclid(1000))
}

pub fn hello(node: &str, protocol: u32) -> Value {
    json!({
        "protocol": protocol, "node": node, "controller_version": "0.0.1-test",
        "platform": {"os": "linux", "os_version": "6.1", "arch": "aarch64"},
        "capabilities": [{"metric": "node.gpu", "available": false, "reason": "no GPU"}],
        "boot_time": 1000, "clock_ms": now_ms(),
    })
}

pub fn event(id: &str, ty: &str, node: Option<&str>, time_ms: i64) -> Value {
    let mut e = json!({
        "specversion": "1.0", "id": id, "source": "/service-manager/test/unit", "type": ty,
        "time": rfc3339(time_ms), "severity": "error", "trust": "system", "service": "svc", "data": {"n": 1},
    });
    if let Some(n) = node {
        e["node"] = json!(n);
    }
    e
}

pub fn columns() -> Value {
    json!([
        {"name": "node.cpu.utilization", "unit": "ratio", "kind": "gauge"},
        {"name": "fs.used", "labels": [["mount", "/"]], "unit": "bytes", "kind": "gauge"},
    ])
}

pub fn push(node: &str, batch: u64, frames: Vec<Value>, events: Vec<Value>, replay: bool) -> Value {
    json!({
        "node": node, "batch": batch, "frames": frames, "events": events, "replay": replay,
        "snapshot": {"services": [{"id": "svc", "managed": true, "desired": "running", "runtime_state": "running",
                                   "health": "healthy", "pid": 42, "restarts": 0, "last_exit": null,
                                   "started_at_ms": null, "spec_revision": null}],
                     "sources": [{"id": "cert-mail", "kind": "cert", "state": "ok", "last_ok_ms": null, "last_error": null}]},
    })
}

pub fn frame(ts: i64, hash: u64, with_columns: bool, cpu: Option<f32>) -> Value {
    let mut f = json!({ "ts_ms": ts, "schema_hash": hash, "values": [cpu, 1000.0] });
    if with_columns {
        f["columns"] = columns();
    }
    f
}

pub fn service_spec(id: &str, node: &str, argv0: &str) -> Value {
    json!({ "id": id, "node": node, "runtime": "launchd", "exec": { "argv": [argv0, "--serve"] } })
}

/// Reads an SSE stream until `n` `id:` lines arrived (or the timeout); returns the ids.
pub fn sse_ids(port: u16, path: &str, token: &str, last_event_id: Option<i64>, n: usize, timeout: Duration, on_open: impl FnOnce()) -> Vec<i64> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\n");
    if let Some(l) = last_event_id {
        req.push_str(&format!("Last-Event-ID: {l}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut on_open = Some(on_open);
    let mut buf = Vec::new();
    let t0 = Instant::now();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&buf).into_owned();
        let ids: Vec<i64> = text.lines().filter_map(|l| l.strip_prefix("id: ").or_else(|| l.strip_prefix("id:"))?.trim().parse().ok()).collect();
        if ids.len() >= n || t0.elapsed() > timeout {
            return ids;
        }
        if text.contains("\r\n\r\n")
            && let Some(f) = on_open.take()
        {
            f();
        }
        match s.read(&mut chunk) {
            Ok(0) => return ids,
            Ok(k) => buf.extend_from_slice(&chunk[..k]),
            Err(_) => {}
        }
    }
}
