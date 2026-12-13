//! Thin Docker Engine API client over the unix socket (architecture.md §5.3).
//! One HTTP/1 connection per request; the API version is negotiated via `GET /_ping`.
//! Only the fields we use are modelled; unknown fields are ignored.

use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::net::UnixStream;

pub type Result<T> = std::result::Result<T, String>;

pub const LABEL: &str = "service-manager.service";
pub const DEFAULT_SOCK: &str = "/var/run/docker.sock";

#[derive(Debug, Clone)]
pub struct Client {
    sock: PathBuf,
    /// Negotiated API version, e.g. "1.47" (empty before `ping`).
    pub api: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct Summary {
    pub id: String,
    pub names: Vec<String>,
    pub state: String,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct Inspect {
    pub id: String,
    pub name: String,
    pub restart_count: i64,
    pub state: State,
    pub config: Config,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct Config {
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct State {
    pub status: String,
    pub running: bool,
    #[serde(rename = "OOMKilled")]
    pub oom_killed: bool,
    pub pid: i64,
    pub exit_code: i64,
    pub started_at: String,
    pub finished_at: String,
    pub health: Option<Health>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct Health {
    pub status: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Event {
    #[serde(rename = "Type")]
    pub typ: String,
    #[serde(rename = "Action")]
    pub action: String,
    #[serde(rename = "Actor")]
    pub actor: Actor,
    pub time: i64,
    #[serde(rename = "timeNano")]
    pub time_nano: i64,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
pub struct Actor {
    #[serde(rename = "ID")]
    pub id: String,
    pub attributes: HashMap<String, String>,
}

/// Percent-encodes a query value (RFC 3986 unreserved characters pass through).
pub fn qenc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

impl Client {
    pub fn new(sock: impl Into<PathBuf>) -> Self {
        Client { sock: sock.into(), api: String::new() }
    }

    async fn send(&self, method: &str, path: &str) -> Result<Response<Incoming>> {
        let stream = UnixStream::connect(&self.sock)
            .await
            .map_err(|e| format!("connect {}: {e}", self.sock.display()))?;
        let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| format!("handshake: {e}"))?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                crate::log!(crate::util::DEBUG, "docker", "connection closed: {e}");
            }
        });
        let uri = if self.api.is_empty() || path.starts_with("/_ping") {
            path.to_string()
        } else {
            format!("/v{}{path}", self.api)
        };
        let req = Request::builder()
            .method(method)
            .uri(&uri)
            .header("Host", "docker")
            .body(Empty::<Bytes>::new())
            .map_err(|e| format!("request {uri}: {e}"))?;
        let resp = tx.send_request(req).await.map_err(|e| format!("{method} {uri}: {e}"))?;
        crate::log!(crate::util::DEBUG, "docker", "{method} {uri} -> {}", resp.status());
        Ok(resp)
    }

    async fn get_bytes(&self, path: &str) -> Result<Bytes> {
        let resp = self.send("GET", path).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await.map_err(|e| format!("GET {path}: body: {e}"))?.to_bytes();
        if !status.is_success() {
            return Err(format!("GET {path}: {status}: {}", String::from_utf8_lossy(&body).trim()));
        }
        Ok(body)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let b = self.get_bytes(path).await?;
        serde_json::from_slice(&b).map_err(|e| format!("GET {path}: decode: {e}"))
    }

    /// `GET /_ping`; stores the daemon's `API-Version` for path prefixes.
    pub async fn ping(&mut self) -> Result<String> {
        let resp = self.send("GET", "/_ping").await?;
        let ver = resp
            .headers()
            .get("API-Version")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .ok_or("ping: no API-Version header")?;
        let status = resp.status();
        let _ = resp.into_body().collect().await;
        if !status.is_success() {
            return Err(format!("ping: {status}"));
        }
        self.api = ver.clone();
        Ok(ver)
    }

    pub async fn version(&self) -> Result<serde_json::Value> {
        self.get_json("/version").await
    }

    /// All containers (running or not) carrying `label` (`key` or `key=value`).
    pub async fn list(&self, label: &str) -> Result<Vec<Summary>> {
        let f = serde_json::json!({ "label": [label] }).to_string();
        self.get_json(&format!("/containers/json?all=1&filters={}", qenc(&f))).await
    }

    pub async fn inspect(&self, id: &str) -> Result<Inspect> {
        self.get_json(&format!("/containers/{}/json", qenc(id))).await
    }

    /// Opens `GET /events` for container events. With `until`, dockerd ends the stream.
    pub async fn events(&self, since: Option<i64>, until: Option<i64>, label: Option<&str>) -> Result<EventStream> {
        let mut f = serde_json::json!({ "type": ["container"] });
        if let Some(l) = label {
            f["label"] = serde_json::json!([l]);
        }
        let mut path = format!("/events?filters={}", qenc(&f.to_string()));
        if let Some(s) = since {
            path.push_str(&format!("&since={s}"));
        }
        if let Some(u) = until {
            path.push_str(&format!("&until={u}"));
        }
        let resp = self.send("GET", &path).await?;
        if !resp.status().is_success() {
            return Err(format!("GET {path}: {}", resp.status()));
        }
        Ok(EventStream { body: resp.into_body(), buf: Vec::new() })
    }
}

/// Newline-delimited JSON objects arriving in arbitrary chunks.
pub struct EventStream {
    body: Incoming,
    buf: Vec<u8>,
}

impl EventStream {
    /// Next event; `Ok(None)` at end of stream.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        loop {
            if let Some(ev) = take_line(&mut self.buf)? {
                return Ok(Some(ev));
            }
            match self.body.frame().await {
                None => {
                    // A trailing object without newline still counts.
                    let rest = std::mem::take(&mut self.buf);
                    let rest = String::from_utf8_lossy(&rest);
                    if rest.trim().is_empty() {
                        return Ok(None);
                    }
                    return serde_json::from_str(rest.trim()).map(Some).map_err(|e| format!("event decode: {e}"));
                }
                Some(Err(e)) => return Err(format!("event stream: {e}")),
                Some(Ok(fr)) => {
                    if let Ok(d) = fr.into_data() {
                        self.buf.extend_from_slice(&d);
                    }
                }
            }
        }
    }
}

fn take_line(buf: &mut Vec<u8>) -> Result<Option<Event>> {
    while let Some(i) = buf.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = buf.drain(..=i).collect();
        let s = String::from_utf8_lossy(&line);
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        return serde_json::from_str(s).map(Some).map_err(|e| format!("event decode: {e}: {s}"));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_events_across_chunks() {
        let mut buf = br#"{"Type":"container","Action":"start","Actor":{"ID":"abc","Attributes":{"name":"x"}},"time":1,"timeNano":10}"#.to_vec();
        assert!(take_line(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"\n\n{\"Type\":\"container\",\"Action\":\"die\",\"x\":1}\n{\"Ty");
        let a = take_line(&mut buf).unwrap().unwrap();
        assert_eq!((a.action.as_str(), a.actor.id.as_str(), a.time_nano), ("start", "abc", 10));
        assert_eq!(take_line(&mut buf).unwrap().unwrap().action, "die");
        assert!(take_line(&mut buf).unwrap().is_none());
        assert_eq!(buf, b"{\"Ty");
    }

    #[test]
    fn encode_filters() {
        assert_eq!(qenc(r#"{"label":["a=b"]}"#), "%7B%22label%22%3A%5B%22a%3Db%22%5D%7D");
    }

    #[test]
    fn inspect_decodes_partial() {
        let j = r#"{"Id":"x","Name":"/n","RestartCount":3,"State":{"Status":"running","Running":true,"OOMKilled":false,"Pid":42,"ExitCode":0,"StartedAt":"2026-01-01T00:00:00.1Z","FinishedAt":"0001-01-01T00:00:00Z","Health":{"Status":"healthy","Log":[]}},"Config":{"Labels":{"service-manager.service":"p0"}},"Extra":1}"#;
        let i: Inspect = serde_json::from_str(j).unwrap();
        assert_eq!(i.restart_count, 3);
        assert_eq!(i.state.pid, 42);
        assert_eq!(i.state.health.unwrap().status, "healthy");
        assert_eq!(i.config.labels[LABEL], "p0");
    }
}
