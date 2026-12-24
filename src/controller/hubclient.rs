//! HTTP/1.1 + JSON client for the controller → hub protocol (`model::proto`). Plain HTTP over the
//! tailnet (WireGuard already encrypts); one connection per request, bearer token auth.

use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::log;
use crate::util::{DEBUG, WARN};

#[derive(Debug, Clone, PartialEq)]
pub struct HubUrl {
    pub host: String,
    pub port: u16,
    pub base: String,
}

impl HubUrl {
    pub fn parse(s: &str) -> Result<HubUrl, String> {
        let rest = s.strip_prefix("http://").ok_or_else(|| format!("hub URL {s:?}: only http:// is supported (the tailnet encrypts)"))?;
        let (hostport, base) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
            None => (rest, String::new()),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => {
                (h.trim_start_matches('[').trim_end_matches(']').to_string(), p.parse::<u16>().map_err(|_| format!("hub URL {s:?}: bad port"))?)
            }
            _ => (hostport.to_string(), 80),
        };
        if host.is_empty() {
            return Err(format!("hub URL {s:?}: no host"));
        }
        Ok(HubUrl { host, port, base })
    }
}

#[derive(Debug)]
pub enum HubError {
    /// Connect/read failure or timeout: the hub is unreachable.
    Network(String),
    /// The hub answered with an error status.
    Status(u16, String),
    /// The body did not decode.
    Decode(String),
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubError::Network(m) => write!(f, "network: {m}"),
            HubError::Status(c, m) => write!(f, "HTTP {c}: {m}"),
            HubError::Decode(m) => write!(f, "decode: {m}"),
        }
    }
}

#[derive(Clone)]
pub struct HubClient {
    url: HubUrl,
    token: String,
}

impl HubClient {
    pub fn new(url: &str, token: String) -> Result<HubClient, String> {
        Ok(HubClient { url: HubUrl::parse(url)?, token })
    }

    async fn request(&self, method: &str, path: &str, body: Option<Vec<u8>>, timeout: Duration) -> Result<Bytes, HubError> {
        let body = body.map(|b| Box::new(move || Ok(b)) as Box<dyn FnOnce() -> Result<Vec<u8>, HubError>>);
        self.request_with(method, path, body, timeout).await
    }

    /// Like `post`, but `make_body` runs only after the TCP connection and HTTP/1 handshake are
    /// established, so a timestamp taken in it excludes DNS and connect time (which can include
    /// retransmits on a lossy path). The hub measures the controller clock against the arrival of
    /// the hello request, so a timestamp taken before connecting made connect time look like clock
    /// skew.
    pub async fn post_after_connect<B, R, F>(&self, path: &str, make_body: F, timeout: Duration) -> Result<R, HubError>
    where
        B: Serialize,
        R: DeserializeOwned,
        F: FnOnce() -> B,
    {
        let body = Box::new(move || serde_json::to_vec(&make_body()).map_err(|e| HubError::Decode(e.to_string())))
            as Box<dyn FnOnce() -> Result<Vec<u8>, HubError>>;
        let r = self.request_with("POST", path, Some(body), timeout).await?;
        decode(&r)
    }

    async fn request_with(
        &self,
        method: &str,
        path: &str,
        body: Option<Box<dyn FnOnce() -> Result<Vec<u8>, HubError> + '_>>,
        timeout: Duration,
    ) -> Result<Bytes, HubError> {
        let t0 = Instant::now();
        let fut = async {
            let addr = if self.url.host.contains(':') {
                format!("[{}]:{}", self.url.host, self.url.port)
            } else {
                format!("{}:{}", self.url.host, self.url.port)
            };
            let stream = tokio::net::TcpStream::connect(&addr).await.map_err(|e| HubError::Network(format!("connect {addr}: {e}")))?;
            let _ = stream.set_nodelay(true);
            let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|e| HubError::Network(format!("handshake: {e}")))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let body = match body {
                Some(make) => Some(make()?),
                None => None,
            };
            let uri = format!("{}{path}", self.url.base);
            let mut req = hyper::Request::builder()
                .method(method)
                .uri(&uri)
                .header("Host", addr.as_str())
                .header("Authorization", format!("Bearer {}", self.token))
                .header("User-Agent", concat!("service-manager-controller/", env!("CARGO_PKG_VERSION")));
            if body.is_some() {
                req = req.header("Content-Type", "application/json");
            }
            let req = req
                .body(Full::new(Bytes::from(body.unwrap_or_default())))
                .map_err(|e| HubError::Network(format!("request: {e}")))?;
            let resp = tx.send_request(req).await.map_err(|e| HubError::Network(format!("{method} {uri}: {e}")))?;
            let status = resp.status();
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map_err(|e| HubError::Network(format!("{method} {uri}: body: {e}")))?
                .to_bytes();
            if !status.is_success() {
                let msg = crate::model::event::sanitize_untrusted(&String::from_utf8_lossy(&bytes), 300);
                return Err(HubError::Status(status.as_u16(), msg));
            }
            Ok(bytes)
        };
        let res = match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err(HubError::Network(format!("{method} {path}: timed out after {} s", timeout.as_secs()))),
        };
        log!(DEBUG, "hub", "{method} {path} -> {} in {} ms", if res.is_ok() { "ok" } else { "error" }, t0.elapsed().as_millis());
        res
    }

    pub async fn post<B: Serialize, R: DeserializeOwned>(&self, path: &str, body: &B, timeout: Duration) -> Result<R, HubError> {
        let b = serde_json::to_vec(body).map_err(|e| HubError::Decode(e.to_string()))?;
        let r = self.request("POST", path, Some(b), timeout).await?;
        decode(&r)
    }

    pub async fn get<R: DeserializeOwned>(&self, path: &str, timeout: Duration) -> Result<R, HubError> {
        let r = self.request("GET", path, None, timeout).await?;
        decode(&r)
    }
}

fn decode<R: DeserializeOwned>(b: &[u8]) -> Result<R, HubError> {
    // `{}` and an empty body both decode as unit-like responses.
    let b: &[u8] = if b.iter().all(|c| c.is_ascii_whitespace()) { b"null" } else { b };
    serde_json::from_slice(b).map_err(|e| {
        log!(WARN, "hub", "undecodable response: {e}");
        HubError::Decode(e.to_string())
    })
}

/// Exponential backoff: 1 s doubling to `max`.
pub struct Backoff {
    cur: Duration,
    max: Duration,
}

impl Backoff {
    pub fn new(max: Duration) -> Backoff {
        Backoff { cur: Duration::from_secs(1), max }
    }
    pub fn next_delay(&mut self) -> Duration {
        let d = self.cur;
        self.cur = (self.cur * 2).min(self.max);
        d
    }
    pub fn reset(&mut self) {
        self.cur = Duration::from_secs(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            HubUrl::parse("http://100.114.202.12:8790").unwrap(),
            HubUrl { host: "100.114.202.12".into(), port: 8790, base: String::new() }
        );
        assert_eq!(HubUrl::parse("http://hub/x/").unwrap(), HubUrl { host: "hub".into(), port: 80, base: "/x".into() });
        assert_eq!(HubUrl::parse("http://[::1]:9").unwrap().host, "::1");
        assert!(HubUrl::parse("https://x").is_err());
        assert!(HubUrl::parse("http://:80").is_err());
    }

    #[test]
    fn deferred_body_is_not_built_before_connect() {
        use std::cell::Cell;
        use std::rc::Rc;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let called = Rc::new(Cell::new(false));
            let c = called.clone();
            // A local port nobody listens on: refused everywhere, also behind a transparent proxy.
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let hub = HubClient::new(&format!("http://127.0.0.1:{port}"), "token".into()).unwrap();
            let res: Result<serde_json::Value, _> = hub
                .post_after_connect("/v1/controller/hello", move || {
                    c.set(true);
                    serde_json::json!({ "clock_ms": 1 })
                }, Duration::from_millis(150))
                .await;
            assert!(res.is_err());
            assert!(!called.get(), "body must not be built when the hub was never connected");
        });
    }

    #[test]
    fn deferred_body_is_built_after_connect_and_sent() {
        use std::cell::Cell;
        use std::rc::Rc;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let cl: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + cl {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                assert!(req.contains("\"clock_ms\":7"), "request body was not the deferred one: {req}");
                let body = r#"{"accepted":true,"hub_time_ms":1,"spec_revision":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });
            let called = Rc::new(Cell::new(false));
            let c = called.clone();
            let hub = HubClient::new(&format!("http://127.0.0.1:{port}"), "token".into()).unwrap();
            let r: serde_json::Value = hub
                .post_after_connect("/v1/controller/hello", move || {
                    c.set(true);
                    serde_json::json!({ "clock_ms": 7 })
                }, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(r["accepted"], true);
            assert!(called.get());
            server.await.unwrap();
        });
    }

    #[test]
    fn backoff_caps() {
        let mut b = Backoff::new(Duration::from_secs(5));
        let v: Vec<u64> = (0..5).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(v, [1, 2, 4, 5, 5]);
        b.reset();
        assert_eq!(b.next_delay().as_secs(), 1);
    }
}
