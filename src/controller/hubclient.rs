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
    fn backoff_caps() {
        let mut b = Backoff::new(Duration::from_secs(5));
        let v: Vec<u64> = (0..5).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(v, [1, 2, 4, 5, 5]);
        b.reset();
        assert_eq!(b.next_delay().as_secs(), 1);
    }
}
