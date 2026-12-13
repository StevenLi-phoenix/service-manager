//! Where the hub is and which token to use, plus the hub call wrapper with error mapping.
//!
//! Hub URL: `--hub`, else `SERVICE_MANAGER_HUB`, else `hub = "..."` in `<state>/cli.toml`.
//! Token: `SERVICE_MANAGER_TOKEN`, else `<state>/cli-token` (must be 0600 and ours).

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

use hyper::Method;
use serde::Deserialize;
use serde_json::Value;

use super::http::{Client, HttpError, Response, Url};
use super::{Args, CtlError};
use crate::paths;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliToml {
    pub hub: Option<String>,
    pub timeout_s: Option<u64>,
}

pub fn cli_toml_path() -> PathBuf {
    paths::state_dir().join("cli.toml")
}

pub fn token_path() -> PathBuf {
    paths::state_dir().join("cli-token")
}

pub fn load_cli_toml() -> Result<CliToml, CtlError> {
    let p = cli_toml_path();
    match std::fs::read_to_string(&p) {
        Ok(s) => toml::from_str(&s).map_err(|e| CtlError::Usage(format!("{}: {e}", p.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CliToml::default()),
        Err(e) => Err(CtlError::Usage(format!("{}: {e}", p.display()))),
    }
}

/// Resolved hub URL and where it came from.
pub fn hub_url(args: &Args) -> Result<(Url, String), CtlError> {
    let (raw, from) = if let Some(h) = args.val("hub") {
        (h.to_string(), "--hub".to_string())
    } else if let Ok(h) = std::env::var("SERVICE_MANAGER_HUB") {
        (h, "SERVICE_MANAGER_HUB".to_string())
    } else if let Some(h) = load_cli_toml()?.hub {
        (h, cli_toml_path().display().to_string())
    } else {
        return Err(CtlError::Usage(format!(
            "no hub configured; pass --hub http://<host>:8790, set SERVICE_MANAGER_HUB, or write hub = \"http://<host>:8790\" to {}",
            cli_toml_path().display()
        )));
    };
    let url = Url::parse(&raw).map_err(|e| CtlError::Usage(format!("{from}: {e}")))?;
    Ok((url, from))
}

/// Token from the environment or the token file; `Ok(None)` when neither exists.
pub fn token() -> Result<Option<String>, CtlError> {
    if let Ok(t) = std::env::var("SERVICE_MANAGER_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Ok(Some(t));
        }
    }
    let p = token_path();
    let md = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CtlError::Usage(format!("{}: {e}", p.display()))),
    };
    let check = token_file_problem(&md);
    if let Some(problem) = check {
        return Err(CtlError::Usage(format!("{}: {problem}; fix with `chmod 600 {}`", p.display(), p.display())));
    }
    let t = std::fs::read_to_string(&p).map_err(|e| CtlError::Usage(format!("{}: {e}", p.display())))?;
    let t = t.trim().to_string();
    Ok(if t.is_empty() { None } else { Some(t) })
}

/// Why a token file is unsafe to use, or None when it is fine.
pub fn token_file_problem(md: &std::fs::Metadata) -> Option<String> {
    let euid = unsafe { libc::geteuid() };
    if md.uid() != euid {
        return Some(format!("owned by uid {}, expected {euid}", md.uid()));
    }
    let mode = md.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Some(format!("mode {mode:o} lets others read the token"));
    }
    None
}

/// A connected hub: the HTTP client plus error mapping to CLI errors.
pub struct Hub {
    pub client: Client,
    pub from: String,
}

impl Hub {
    pub fn connect(args: &Args) -> Result<Hub, CtlError> {
        let (url, from) = hub_url(args)?;
        let secs = match args.num::<u64>("timeout")? {
            Some(s) => s,
            None => load_cli_toml().ok().and_then(|c| c.timeout_s).unwrap_or(30),
        };
        Ok(Hub { client: Client::new(url, token()?, Duration::from_secs(secs.max(1))), from })
    }

    pub fn raw(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<Response, CtlError> {
        self.client.call(method, path, query, body, timeout).map_err(|e| self.unreachable(e))
    }

    pub fn unreachable(&self, e: HttpError) -> CtlError {
        match e {
            HttpError::Unreachable(msg) => CtlError::Unreachable {
                msg: format!("hub unreachable: {msg}"),
                hint: format!(
                    "hub URL from {}; run `service-manager doctor`. The hub runs on openwrt (`/etc/init.d/service-manager-hub status`); the tailnet ACL must allow this node to reach its port",
                    self.from
                ),
            },
            HttpError::Other(msg) => CtlError::failed(msg, ""),
        }
    }

    /// Request that must succeed (2xx); the JSON body is returned.
    pub fn call(&self, method: Method, path: &str, query: &[(&str, String)], body: Option<&Value>) -> Result<Value, CtlError> {
        let r = self.raw(method, path, query, body, None)?;
        check(&r, path)?;
        r.json().map_err(|e| CtlError::failed(e, "the hub and CLI versions may differ; compare `service-manager version` on both"))
    }

    pub fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, CtlError> {
        self.call(Method::GET, path, query, None)
    }
    pub fn post(&self, path: &str, query: &[(&str, String)], body: &Value) -> Result<Value, CtlError> {
        self.call(Method::POST, path, query, Some(body))
    }
    pub fn delete(&self, path: &str) -> Result<Value, CtlError> {
        self.call(Method::DELETE, path, &[], None)
    }
}

/// Maps a non-2xx response to an error whose hint says what to do.
pub fn check(r: &Response, path: &str) -> Result<(), CtlError> {
    if r.status.is_success() {
        return Ok(());
    }
    let code = r.status.as_u16();
    let body = r.json().unwrap_or(Value::Null);
    let hub_msg = body
        .get("error")
        .and_then(|e| e.as_str().map(str::to_string).or_else(|| e.get("message").and_then(Value::as_str).map(str::to_string)))
        .or_else(|| body.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(&r.body).chars().take(500).collect());
    let hint = match code {
        401 => format!(
            "the hub rejected the token: set SERVICE_MANAGER_TOKEN or write it to {} (chmod 600); an admin mints one with `service-manager hub token create`",
            token_path().display()
        ),
        403 => "the token lacks the scope for this (read / events / logs / operate:<id> / deploy:<id> / admin); ask the admin for a token with that scope".into(),
        404 => "not found: list what exists with `service-manager services` or `service-manager nodes`".into(),
        409 => "conflict with the current state (e.g. a precondition such as a drain check failed); read the message, wait, then retry".into(),
        410 => "the cursor is older than the hub's retention; restart from the latest seq".into(),
        422 | 400 => "the request was rejected as invalid; fix the input named in the message".into(),
        423 => "a maintenance silence blocks non-admin operations; wait for it to end or use an admin token".into(),
        502..=504 => "the hub could not reach the node's controller; check `service-manager nodes` for its connectivity".into(),
        _ => "see the hub log on openwrt (`logread -e service-manager`)".into(),
    };
    Err(CtlError::Failed { msg: format!("{path}: HTTP {code}: {hub_msg}"), hint, status: Some(code) })
}
