//! Minimal blocking HTTP/1.1 client over hyper for the CLI and the cutover tool.
//! Plain HTTP only: the hub is reached over the tailnet (WireGuard), never the public internet.

use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;

/// Responses larger than this are cut off (logs and state are bounded by the hub anyway).
const MAX_BODY: usize = 16 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Url {
    pub host: String,
    pub port: u16,
    /// Path prefix without trailing slash ("" for the root).
    pub prefix: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url, String> {
        let rest = if let Some(r) = s.strip_prefix("http://") {
            r
        } else if s.starts_with("https://") {
            return Err(format!(
                "{s}: https is not supported; use http://<host>:<port> over the tailnet (WireGuard already encrypts it)"
            ));
        } else {
            return Err(format!("{s}: expected http://<host>[:port][/prefix]"));
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(format!("{s}: missing host"));
        }
        let (host, port) = if let Some(h) = authority.strip_prefix('[') {
            // [v6]:port
            let end = h.find(']').ok_or_else(|| format!("{s}: bad IPv6 literal"))?;
            let host = &h[..end];
            let port = match &h[end + 1..] {
                "" => 80,
                p => p.trim_start_matches(':').parse().map_err(|_| format!("{s}: bad port"))?,
            };
            (host.to_string(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse().map_err(|_| format!("{s}: bad port"))?),
                None => (authority.to_string(), 80),
            }
        };
        Ok(Url { host, port, prefix: path.to_string() })
    }

    pub fn display(&self) -> String {
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("http://{h}:{}{}", self.port, self.prefix)
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub date: Option<String>,
    pub body: Bytes,
}

impl Response {
    pub fn json(&self) -> Result<serde_json::Value, String> {
        if self.body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&self.body).map_err(|e| format!("hub returned invalid JSON ({e})"))
    }
}

#[derive(Debug)]
pub enum HttpError {
    /// Connect failed, timed out or the connection broke before a full response: retryable.
    Unreachable(String),
    /// Anything else (bad request built locally).
    Other(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Unreachable(m) | HttpError::Other(m) => f.write_str(m),
        }
    }
}

pub struct Client {
    pub base: Url,
    token: Option<String>,
    pub timeout: Duration,
    rt: tokio::runtime::Runtime,
}

impl Client {
    pub fn new(base: Url, token: Option<String>, timeout: Duration) -> Client {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        Client { base, token, timeout, rt }
    }

    /// One request. `query` pairs are percent-encoded; `body` is sent as JSON.
    pub fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<Response, HttpError> {
        let mut uri = format!("{}{}", self.base.prefix, path);
        let q: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
        if !q.is_empty() {
            uri.push('?');
            uri.push_str(&q.join("&"));
        }
        let host_hdr = if self.base.port == 80 { self.base.host.clone() } else { format!("{}:{}", self.base.host, self.base.port) };
        let mut b = Request::builder().method(method.clone()).uri(&uri).header("host", host_hdr).header("accept", "application/json");
        if let Some(t) = &self.token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        if method != Method::GET {
            // Every write carries an Idempotency-Key (architecture §10.4).
            b = b.header("idempotency-key", crate::model::event::ulid(crate::util::now_ms()));
        }
        let payload = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Bytes::from(serde_json::to_vec(v).unwrap_or_default())
            }
            None => Bytes::new(),
        };
        let req = b.body(Full::new(payload)).map_err(|e| HttpError::Other(format!("bad request: {e}")))?;
        let addr = (self.base.host.clone(), self.base.port);
        let t = timeout.unwrap_or(self.timeout);
        let target = self.base.display();
        self.rt.block_on(async move {
            let stream = match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(addr)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return Err(HttpError::Unreachable(format!("connect {target}: {e}"))),
                Err(_) => return Err(HttpError::Unreachable(format!("connect {target}: timed out after 5 s"))),
            };
            let _ = stream.set_nodelay(true);
            let work = async {
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(|e| HttpError::Unreachable(format!("{target}: {e}")))?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let resp = sender.send_request(req).await.map_err(|e| HttpError::Unreachable(format!("{target}: {e}")))?;
                let status = resp.status();
                let date = resp.headers().get("date").and_then(|v| v.to_str().ok()).map(str::to_string);
                let body = http_body_util::Limited::new(resp.into_body(), MAX_BODY)
                    .collect()
                    .await
                    .map_err(|e| HttpError::Unreachable(format!("{target}: reading response: {e}")))?
                    .to_bytes();
                Ok(Response { status, date, body })
            };
            match tokio::time::timeout(t, work).await {
                Ok(r) => r,
                Err(_) => Err(HttpError::Unreachable(format!("{target}: no response within {} s", t.as_secs()))),
            }
        })
    }
}

/// Percent-encodes everything outside the RFC 3986 unreserved set.
pub fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// Parses an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix ms.
pub fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = MON.iter().position(|x| *x == parts[2])? + 1;
    let iso = format!("{}-{m:02}-{:0>2}T{}Z", parts[3], parts[1], parts[4]);
    crate::model::event::parse_rfc3339_ms(&iso)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parse() {
        let u = Url::parse("http://openwrt:8790").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.prefix.as_str()), ("openwrt", 8790, ""));
        let u = Url::parse("http://100.1.2.3:8790/sm/").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.prefix.as_str()), ("100.1.2.3", 8790, "/sm"));
        let u = Url::parse("http://[::1]:9/").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 9));
        assert_eq!(Url::parse("http://h").unwrap().port, 80);
        assert!(Url::parse("https://h").unwrap_err().contains("tailnet"));
        assert!(Url::parse("h:1").is_err());
    }

    #[test]
    fn encoding_and_dates() {
        assert_eq!(enc("service.*"), "service.%2A");
        assert_eq!(enc("a b&c"), "a%20b%26c");
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777_000));
        assert_eq!(parse_http_date("garbage"), None);
    }
}
