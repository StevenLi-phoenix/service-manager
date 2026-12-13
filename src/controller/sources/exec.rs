//! I/O helpers shared by sources: subprocesses with a timeout and bounded output, plain-HTTP GET
//! over hyper, HTTPS through a `curl` subprocess (no TLS crate in the binary).

use std::process::Stdio;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug)]
pub struct CmdOut {
    /// Exit code; None when killed by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CmdOut {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    /// Last `max` bytes of stdout+stderr, lossy UTF-8 (for failure details).
    pub fn tail(&self, max: usize) -> String {
        let mut all = self.stdout.clone();
        if !self.stderr.is_empty() {
            if !all.is_empty() {
                all.push(b'\n');
            }
            all.extend_from_slice(&self.stderr);
        }
        let start = all.len().saturating_sub(max);
        String::from_utf8_lossy(&all[start..]).trim().to_string()
    }
}

#[derive(Debug, PartialEq)]
pub enum CmdErr {
    /// Could not start (not found, permission): a fault of the check itself.
    Spawn(String),
    /// Ran past the timeout and was killed (whole process group).
    Timeout,
    Io(String),
}

impl std::fmt::Display for CmdErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CmdErr::Spawn(e) => write!(f, "spawn: {e}"),
            CmdErr::Timeout => write!(f, "timed out"),
            CmdErr::Io(e) => write!(f, "io: {e}"),
        }
    }
}

async fn read_capped<R: AsyncRead + Unpin>(r: Option<R>, cap: usize) -> Vec<u8> {
    let Some(mut r) = r else { return vec![] };
    let mut buf = Vec::new();
    let _ = (&mut r).take(cap as u64).read_to_end(&mut buf).await;
    // Keep draining so the child never blocks on a full pipe.
    let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
    buf
}

/// Runs `argv` (no shell) in its own process group with stdin closed; kills the group on timeout.
/// stdout/stderr are kept up to `cap` bytes each.
pub async fn run_cmd(argv: &[String], timeout: Duration, cap: usize) -> Result<CmdOut, CmdErr> {
    run_cmd_input(argv, None, timeout, cap).await
}

/// [`run_cmd`] with `input` written to the child's stdin (then closed).
pub async fn run_cmd_input(argv: &[String], input: Option<Vec<u8>>, timeout: Duration, cap: usize) -> Result<CmdOut, CmdErr> {
    use tokio::io::AsyncWriteExt;
    let Some((prog, args)) = argv.split_first() else {
        return Err(CmdErr::Spawn("empty argv".into()));
    };
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| CmdErr::Spawn(format!("{prog}: {e}")))?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let feed = async move {
        if let (Some(mut w), Some(data)) = (stdin, input) {
            let _ = w.write_all(&data).await;
        }
    };
    let out = read_capped(child.stdout.take(), cap);
    let err = read_capped(child.stderr.take(), cap);
    let all = async {
        let (_, o, e, st) = tokio::join!(feed, out, err, child.wait());
        (o, e, st)
    };
    match tokio::time::timeout(timeout, all).await {
        Ok((stdout, stderr, Ok(st))) => Ok(CmdOut { code: st.code(), stdout, stderr }),
        Ok((_, _, Err(e))) => Err(CmdErr::Io(e.to_string())),
        Err(_) => {
            if let Some(pid) = pid {
                // SAFETY: plain syscall; negative pid = the process group we created.
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            Err(CmdErr::Timeout)
        }
    }
}

/// Parsed `http://host[:port]/path` (no userinfo).
#[derive(Debug, PartialEq)]
pub struct HttpUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_http_url(url: &str) -> Result<HttpUrl, String> {
    let rest = url.strip_prefix("http://").ok_or_else(|| format!("not an http:// URL: {url:?}"))?;
    let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, path) = rest.split_at(split);
    let path = path.split('#').next().unwrap_or("");
    let path = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    if auth.contains('@') {
        return Err("userinfo in URL is not supported".into());
    }
    let (host, port) = if let Some(v6) = auth.strip_prefix('[') {
        let end = v6.find(']').ok_or("bad IPv6 host")?;
        let host = &v6[..end];
        let port = match &v6[end + 1..] {
            "" => 80,
            p => p.strip_prefix(':').and_then(|p| p.parse().ok()).ok_or("bad port")?,
        };
        (host.to_string(), port)
    } else {
        match auth.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| format!("bad port {p:?}"))?),
            None => (auth.to_string(), 80),
        }
    };
    if host.is_empty() {
        return Err("empty host".into());
    }
    Ok(HttpUrl { host, port, path })
}

/// Result of an HTTP GET probe.
#[derive(Debug)]
pub enum HttpErr {
    /// The probe itself cannot work (bad URL, DNS, curl missing): a source fault.
    Setup(String),
    /// The target did not answer properly (refused, reset, timeout, TLS failure).
    Target(String),
}

/// GET `url`, returning the status and up to `body_cap` bytes of body (0 = do not read the body).
pub async fn http_get(url: &str, timeout: Duration, body_cap: usize) -> Result<(u16, Vec<u8>), HttpErr> {
    if url.starts_with("https://") {
        return curl_get(url, timeout, body_cap).await;
    }
    let u = parse_http_url(url).map_err(HttpErr::Setup)?;
    let fut = async {
        let mut addrs = tokio::net::lookup_host((u.host.as_str(), u.port))
            .await
            .map_err(|e| HttpErr::Setup(format!("resolve {}: {e}", u.host)))?;
        let addr = addrs.next().ok_or_else(|| HttpErr::Setup(format!("resolve {}: no address", u.host)))?;
        let stream = tokio::net::TcpStream::connect(addr).await.map_err(|e| HttpErr::Target(format!("connect {addr}: {e}")))?;
        let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| HttpErr::Target(format!("handshake: {e}")))?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let host_hdr = if u.port == 80 { u.host.clone() } else { format!("{}:{}", u.host, u.port) };
        let req = hyper::Request::get(&u.path)
            .header("Host", host_hdr)
            .header("User-Agent", "service-manager")
            .body(Empty::<Bytes>::new())
            .map_err(|e| HttpErr::Setup(format!("request: {e}")))?;
        let resp = tx.send_request(req).await.map_err(|e| HttpErr::Target(format!("GET: {e}")));
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                conn_task.abort();
                return Err(e);
            }
        };
        let status = resp.status().as_u16();
        let mut body = Vec::new();
        if body_cap > 0 {
            let mut b = resp.into_body();
            while let Some(fr) = b.frame().await {
                let fr = fr.map_err(|e| HttpErr::Target(format!("body: {e}")))?;
                if let Ok(d) = fr.into_data() {
                    if body.len() + d.len() > body_cap {
                        conn_task.abort();
                        return Err(HttpErr::Target(format!("body exceeds {body_cap} bytes")));
                    }
                    body.extend_from_slice(&d);
                }
            }
        }
        conn_task.abort();
        Ok((status, body))
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err(HttpErr::Target(format!("timed out after {} ms", timeout.as_millis()))),
    }
}

/// curl exit codes that mean the probe is misconfigured rather than the target unhealthy.
fn curl_setup_error(code: i32) -> bool {
    matches!(code, 1 | 2 | 3 | 6 | 27 | 43)
}

async fn curl_get(url: &str, timeout: Duration, body_cap: usize) -> Result<(u16, Vec<u8>), HttpErr> {
    let secs = format!("{:.1}", timeout.as_secs_f64().max(0.5));
    let mut argv: Vec<String> = ["curl", "-sS", "-A", "service-manager", "--max-time", &secs, "-w", "\n%{http_code}"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if body_cap == 0 {
        argv.extend(["-o".into(), "/dev/null".into()]);
    } else {
        argv.extend(["--max-filesize".into(), body_cap.to_string()]);
    }
    argv.push(url.to_string());
    let out = run_cmd(&argv, timeout + Duration::from_secs(2), body_cap + 64).await.map_err(|e| match e {
        CmdErr::Timeout => HttpErr::Target("timed out".into()),
        e => HttpErr::Setup(format!("curl: {e}")),
    })?;
    let code = out.code.unwrap_or(-1);
    if code != 0 {
        let msg = format!("curl exit {code}: {}", super::text::clip(&String::from_utf8_lossy(&out.stderr).trim().replace('\n', " "), 200));
        return Err(if curl_setup_error(code) { HttpErr::Setup(msg) } else { HttpErr::Target(msg) });
    }
    let mut body = out.stdout;
    let Some(nl) = body.iter().rposition(|&b| b == b'\n') else {
        return Err(HttpErr::Target("no HTTP status from curl".into()));
    };
    let status = String::from_utf8_lossy(body.get(nl + 1..).unwrap_or_default()).trim().parse::<u16>();
    body.truncate(nl);
    match status {
        Ok(s) if s > 0 => Ok((s, body)),
        _ => Err(HttpErr::Target("no HTTP status from curl".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_urls() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:8096/jobs?x=1").unwrap(),
            HttpUrl { host: "127.0.0.1".into(), port: 8096, path: "/jobs?x=1".into() }
        );
        assert_eq!(parse_http_url("http://h").unwrap().path, "/");
        assert_eq!(parse_http_url("http://h?a").unwrap().path, "/?a");
        assert_eq!(parse_http_url("http://[::1]:9/x#f").unwrap(), HttpUrl { host: "::1".into(), port: 9, path: "/x".into() });
        assert!(parse_http_url("http://u:p@h/").is_err());
        assert!(parse_http_url("http://h:99999/").is_err());
        assert!(parse_http_url("ftp://h/").is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn command_timeout_kills_group_and_output_is_capped() {
        let sh = |s: &str| vec!["/bin/sh".to_string(), "-c".into(), s.into()];
        let t0 = std::time::Instant::now();
        assert_eq!(run_cmd(&sh("sleep 30 & sleep 30"), Duration::from_millis(200), 100).await.unwrap_err(), CmdErr::Timeout);
        assert!(t0.elapsed() < Duration::from_secs(5));
        let out = run_cmd(&sh("yes | head -c 100000; echo err >&2; exit 3"), Duration::from_secs(5), 1000).await.unwrap();
        assert_eq!((out.code, out.stdout.len(), out.stderr.as_slice()), (Some(3), 1000, &b"err\n"[..]));
        let cat = run_cmd_input(&["/bin/cat".to_string()], Some(b"piped".to_vec()), Duration::from_secs(5), 100).await.unwrap();
        assert_eq!(cat.stdout, b"piped");
        assert!(matches!(run_cmd(&["/nonexistent/x".to_string()], Duration::from_secs(1), 10).await, Err(CmdErr::Spawn(_))));
    }
}
