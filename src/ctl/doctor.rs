//! `service-manager doctor`: local checks that explain why something does not work.
//! Checks: binary path and (macOS) signing identity, Full Disk Access probe, controller job loaded,
//! token file permissions, hub reachable, clock skew against the hub.
//! The FDA probe opens `~/Library/Safari` (a TCC-protected directory) and never touches /Volumes.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use hyper::Method;
use serde::Serialize;
use serde_json::json;

use super::config::{self, Hub};
use super::{parse_args, CtlError};
use crate::paths;

pub const IDENTIFIER: &str = "app.lishuyu.service-manager";
pub const TEAM: &str = "88U7V98QAC";
pub const CONTROLLER_LABEL: &str = "app.lishuyu.service-manager.controller";

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    /// ok | warn | fail
    pub status: &'static str,
    pub detail: String,
    pub hint: String,
}

fn ok(name: &'static str, detail: impl Into<String>) -> Check {
    Check { name, status: "ok", detail: detail.into(), hint: String::new() }
}
fn warn(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { name, status: "warn", detail: detail.into(), hint: hint.into() }
}
fn fail(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { name, status: "fail", detail: detail.into(), hint: hint.into() }
}

pub fn install_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        paths::home().join("srv/bin/service-manager")
    } else {
        PathBuf::from("/usr/local/bin/service-manager")
    }
}

pub fn run(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &["fda-probe", "offline"])?;
    if a.flag("fda-probe") {
        // Used by `cutover-from-ams` through a one-shot launchd job: reports the FDA of the
        // process launchd started (the installed binary), not of a terminal.
        let (granted, detail) = fda_probe();
        println!("{}", json!({"fda": granted, "detail": detail, "exe": std::env::current_exe().ok()}));
        return Ok(());
    }
    let mut checks = Vec::new();
    checks.push(binary_check());
    if cfg!(target_os = "macos") {
        checks.push(signature_check());
        let (granted, detail) = fda_probe();
        checks.push(if granted {
            ok("fda", format!("this process can read protected files ({detail})"))
        } else {
            fail(
                "fda",
                format!("this process cannot read protected files ({detail})"),
                format!(
                    "grant Full Disk Access to {} in System Settings → Privacy & Security → Full Disk Access (the user does this once). When doctor runs from a terminal the result is the terminal's grant; services inherit service-manager's own",
                    install_path().display()
                ),
            )
        });
    }
    checks.push(controller_check());
    checks.push(token_check());
    if !a.flag("offline") {
        checks.extend(hub_checks(&a));
    }
    let all_ok = checks.iter().all(|c| c.status != "fail");
    if a.json() {
        println!("{}", json!({"ok": all_ok, "checks": checks}));
    } else {
        let mut t = super::table::Table::new(&["check", "status", "detail"]);
        for c in &checks {
            t.row(vec![c.name.into(), c.status.into(), c.detail.clone()]);
        }
        t.print();
        for c in checks.iter().filter(|c| !c.hint.is_empty()) {
            println!("{}: {}", c.name, c.hint);
        }
    }
    if all_ok {
        Ok(())
    } else {
        // Already reported in full; exit 1 without a second message.
        std::process::exit(super::EXIT_FAILED);
    }
}

fn binary_check() -> Check {
    let exe = std::env::current_exe().map(|p| p.canonicalize().unwrap_or(p)).unwrap_or_default();
    let want = install_path();
    let want_c = want.canonicalize().unwrap_or(want.clone());
    if exe == want_c {
        ok("binary", exe.display().to_string())
    } else if want.exists() {
        warn("binary", format!("running {}; installed copy at {}", exe.display(), want.display()), "")
    } else {
        warn(
            "binary",
            format!("running {}; nothing installed at {}", exe.display(), want.display()),
            "install with deploy/install-macos.sh (macOS) or deploy/install-linux.sh",
        )
    }
}

/// `codesign -dv` identity of a binary: (Identifier, TeamIdentifier).
pub fn codesign_identity(path: &Path) -> Result<(String, String), String> {
    let out = Command::new("codesign").arg("-dv").arg(path).output().map_err(|e| format!("codesign: {e}"))?;
    let text = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(text.lines().next().unwrap_or("codesign failed").to_string());
    }
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim().to_string();
    Ok((get("Identifier="), get("TeamIdentifier=")))
}

fn signature_check() -> Check {
    let target = if install_path().exists() { install_path() } else { std::env::current_exe().unwrap_or_default() };
    match codesign_identity(&target) {
        Ok((id, team)) if id == IDENTIFIER && team == TEAM => ok("signature", format!("{} {id} team {team}", target.display())),
        Ok((id, team)) => fail(
            "signature",
            format!("{}: identifier {id:?} team {team:?}", target.display()),
            format!(
                "re-sign with the Developer ID: codesign --force --sign <cert SHA-1> --identifier {IDENTIFIER} --options runtime --timestamp <binary>; another identity loses the FDA grant"
            ),
        ),
        Err(e) => fail("signature", format!("{}: {e}", target.display()), "the binary is unsigned; sign it as described in README"),
    }
}

/// Opens a TCC-protected directory without reading file contents.
pub fn fda_probe() -> (bool, String) {
    let p = paths::home().join("Library/Safari");
    match std::fs::read_dir(&p) {
        Ok(_) => (true, format!("opened {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, format!("{} does not exist; probe inconclusive", p.display())),
        Err(e) => (false, format!("{}: {e}", p.display())),
    }
}

fn controller_check() -> Check {
    if cfg!(target_os = "macos") {
        let uid = unsafe { libc::getuid() };
        let target = format!("gui/{uid}/{CONTROLLER_LABEL}");
        match Command::new("launchctl").args(["print", &target]).output() {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let pid = text.lines().find_map(|l| l.trim().strip_prefix("pid = ")).map(str::to_string);
                match pid {
                    Some(pid) => ok("controller", format!("{target} running, pid {pid}")),
                    None => warn("controller", format!("{target} loaded but not running"), format!("launchctl kickstart {target}; logs in ~/srv/logs/service-manager/")),
                }
            }
            Ok(_) => fail(
                "controller",
                format!("{target} not loaded"),
                format!("launchctl bootstrap gui/{uid} ~/Library/LaunchAgents/{CONTROLLER_LABEL}.plist (deploy/install-macos.sh writes it)"),
            ),
            Err(e) => warn("controller", format!("launchctl: {e}"), ""),
        }
    } else if Path::new("/etc/init.d/service-manager-controller").exists() && !Path::new("/run/systemd/system").exists() {
        match Command::new("ubus").args(["call", "service", "list", r#"{"name":"service-manager-controller"}"#]).output() {
            Ok(o) if String::from_utf8_lossy(&o.stdout).contains("\"running\": true") => ok("controller", "procd service-manager-controller running"),
            _ => fail("controller", "procd service-manager-controller not running", "/etc/init.d/service-manager-controller start; logread -e service-manager"),
        }
    } else {
        match Command::new("systemctl").args(["is-active", "service-manager-controller"]).output() {
            Ok(o) if o.status.success() => ok("controller", "systemd service-manager-controller active"),
            Ok(o) => fail(
                "controller",
                format!("systemd service-manager-controller {}", String::from_utf8_lossy(&o.stdout).trim()),
                "systemctl start service-manager-controller; journalctl -u service-manager-controller -n 50",
            ),
            Err(e) => warn("controller", format!("systemctl: {e}"), ""),
        }
    }
}

fn token_check() -> Check {
    if std::env::var("SERVICE_MANAGER_TOKEN").map(|t| !t.trim().is_empty()).unwrap_or(false) {
        return ok("token", "from SERVICE_MANAGER_TOKEN");
    }
    let p = config::token_path();
    match std::fs::metadata(&p) {
        Ok(md) => match config::token_file_problem(&md) {
            None => ok("token", format!("{} (0600)", p.display())),
            Some(problem) => fail("token", format!("{}: {problem}", p.display()), format!("chmod 600 {}", p.display())),
        },
        Err(_) => warn(
            "token",
            format!("no SERVICE_MANAGER_TOKEN and no {}", p.display()),
            "an admin mints one with `service-manager hub token create`; store it 0600 in that file",
        ),
    }
}

fn hub_checks(a: &super::Args) -> Vec<Check> {
    let hub = match Hub::connect(a) {
        Ok(h) => h,
        Err(CtlError::Usage(m)) => return vec![warn("hub", m, "")],
        Err(e) => return vec![fail("hub", format!("{e:?}"), "")],
    };
    let t0 = crate::util::now_ms();
    let start = Instant::now();
    let r = hub.raw(Method::GET, "/v1/state", &[], None, None);
    let rtt = start.elapsed().as_millis() as i64;
    let resp = match r {
        Ok(r) => r,
        Err(CtlError::Unreachable { msg, hint }) => return vec![fail("hub", msg, hint)],
        Err(e) => return vec![fail("hub", format!("{e:?}"), "")],
    };
    let mut out = Vec::new();
    let url = hub.client.base.display();
    match config::check(&resp, "/v1/state") {
        Ok(()) => out.push(ok("hub", format!("{url} answered in {rtt} ms (from {})", hub.from))),
        Err(CtlError::Failed { msg, hint, .. }) => out.push(fail("hub", format!("{url}: {msg}"), hint)),
        Err(e) => out.push(fail("hub", format!("{e:?}"), "")),
    }
    match resp.date.as_deref().and_then(super::http::parse_http_date) {
        Some(hub_ms) => {
            // Date has 1 s resolution: compare against the midpoint, allow the rounding.
            let skew = hub_ms + 500 - (t0 + rtt / 2);
            if skew.abs() <= 2_000 {
                out.push(ok("clock", format!("skew {skew:+} ms (±1 s resolution)")));
            } else {
                out.push(warn("clock", format!("skew {skew:+} ms against the hub"), "check NTP on both machines (`sntp -sS time.apple.com` on macOS, `chronyc tracking` on Linux)"));
            }
        }
        None => out.push(warn("clock", "hub sent no Date header", "")),
    }
    out
}
