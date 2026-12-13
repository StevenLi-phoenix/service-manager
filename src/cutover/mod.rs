//! `service-manager import-ams` and `service-manager cutover-from-ams` (macOS, mini; plan.md §2
//! and "切换"). Both are built to be run once by the operator, and tested against a fake AMS
//! tree with fake `launchctl` / `ams` executables (tests/cutover.rs).

pub mod ams;
pub mod import;
pub mod launchd;
pub mod run;

use std::path::PathBuf;

use crate::ctl::CtlError;
use crate::paths;

/// Where everything lives on mini. All defaults derive from `$HOME`, so tests point HOME at a
/// temporary directory.
#[derive(Debug, Clone)]
pub struct Layout {
    /// AMS state dir (`AMS_STATE_DIR`): services/<id>/{service.toml,root}, secrets/, state/ports.json.
    pub ams_state: PathBuf,
    /// New service homes: `~/srv/var/<id>`.
    pub var_root: PathBuf,
    /// Per-service logs: `~/srv/logs/<id>/{stdout,stderr}.log`.
    pub logs_root: PathBuf,
    pub launch_agents: PathBuf,
    /// The installed, signed binary every LaunchAgent starts.
    pub sm_bin: PathBuf,
    /// AMS CLI (`ams ctl ...`).
    pub ams_bin: PathBuf,
    /// Where AMS's LaunchAgent plists are parked for the 14-day rollback window.
    pub archive: PathBuf,
    /// service-manager state dir (journal, secrets, launch.json).
    pub state: PathBuf,
}

impl Layout {
    pub fn new(ams_state: Option<&str>, ams_bin: Option<&str>) -> Layout {
        let home = paths::home();
        let ams_bin = ams_bin
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("SERVICE_MANAGER_AMS_BIN").map(PathBuf::from))
            .unwrap_or_else(|| home.join("srv/ams/.venv/bin/ams"));
        Layout {
            ams_state: ams_state.map(expand_tilde).unwrap_or_else(|| home.join("srv/.ams")),
            var_root: home.join("srv/var"),
            logs_root: home.join("srv/logs"),
            launch_agents: home.join("Library/LaunchAgents"),
            sm_bin: home.join("srv/bin/service-manager"),
            ams_bin,
            archive: home.join("srv/.ams-cutover-archive"),
            state: paths::state_dir(),
        }
    }
    pub fn ams_root(&self, id: &str) -> PathBuf {
        self.ams_state.join("services").join(id).join("root")
    }
    pub fn new_home(&self, id: &str) -> PathBuf {
        self.var_root.join(id)
    }
    pub fn default_decls(&self) -> PathBuf {
        self.state.join("imported-ams")
    }
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        paths::home()
    } else if let Some(rest) = s.strip_prefix("~/") {
        paths::home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

pub fn main(cmd: &str, p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let json_hint = std::env::args().any(|a| a == "--json");
    let r = match cmd {
        "import-ams" => import::run(p),
        _ => run::main(p),
    };
    Ok(match r {
        Ok(code) => code,
        Err(e) => {
            e.print(json_hint);
            e.code()
        }
    })
}

/// Writes a file atomically (temp file in the same directory, then rename) with `mode`.
pub fn write_atomic(path: &std::path::Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or_else(|| format!("{}: no parent directory", path.display()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{}.tmp{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("f"), std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(data).and_then(|_| f.sync_all()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {} → {}: {e}", tmp.display(), path.display()))
}

/// Creates a directory chain and sets the last component to `mode`.
pub fn mkdir_mode(dir: &std::path::Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Copies the named AMS secret files of `id` into service-manager's store (`<state>/secrets/<id>/`,
/// dirs 0700, files 0600). Values pass file to file and are never printed or logged.
/// Returns the names whose destination file did not exist before (for rollback).
pub fn copy_secrets(layout: &Layout, id: &str, names: &[String]) -> Result<Vec<String>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    if names.is_empty() {
        return Ok(Vec::new());
    }
    mkdir_mode(&layout.state, 0o700)?;
    mkdir_mode(&layout.state.join("secrets"), 0o700)?;
    let dst_dir = layout.state.join("secrets").join(id);
    mkdir_mode(&dst_dir, 0o700)?;
    let mut created = Vec::new();
    for n in names {
        if !crate::launch::valid_secret_name(n) {
            return Err(format!("{id}: invalid secret name {n:?}"));
        }
        let src = layout.ams_state.join("secrets").join(id).join(n);
        let dst = dst_dir.join(n);
        let existed = dst.exists();
        let mut from = std::fs::File::open(&src).map_err(|e| format!("{id}: secret {n} in AMS: {e}"))?;
        let tmp = dst_dir.join(format!(".{n}.tmp{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut to = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::io::copy(&mut from, &mut to).and_then(|_| to.sync_all()).map_err(|e| format!("{id}: copying secret {n}: {e}"))?;
        std::fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        if !existed {
            created.push(n.clone());
        }
    }
    Ok(created)
}

pub(crate) fn usage(msg: impl Into<String>) -> CtlError {
    CtlError::Usage(msg.into())
}
