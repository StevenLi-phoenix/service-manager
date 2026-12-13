//! Filesystem layout.
//!
//! State directory (0700, owned by the controller's user):
//! - macOS and non-root Linux: `~/.local/state/service-manager/` (`$XDG_STATE_HOME` honoured on Linux)
//! - root on Linux / OpenWrt: `/var/lib/service-manager/`
//! - `SERVICE_MANAGER_STATE_DIR` overrides both (tests, rehearsals).
//!
//! Inside it:
//! - `services/<id>/launch.json` — what `service-manager launch <id>` starts (0600)
//! - `secrets/<id>/<NAME>` — one secret value per file (0600)

use std::path::PathBuf;

pub fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("SERVICE_MANAGER_STATE_DIR") {
        return PathBuf::from(p);
    }
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::geteuid() } == 0 {
            return PathBuf::from("/var/lib/service-manager");
        }
        if let Some(x) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(x).join("service-manager");
        }
    }
    home().join(".local/state/service-manager")
}

pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME") {
        return PathBuf::from(h);
    }
    // launchd always sets HOME; fall back to the passwd entry anyway.
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
            return PathBuf::from(dir.to_string_lossy().into_owned());
        }
    }
    PathBuf::from("/")
}

pub fn service_dir(id: &str) -> PathBuf {
    state_dir().join("services").join(id)
}

pub fn launch_spec(id: &str) -> PathBuf {
    service_dir(id).join("launch.json")
}

pub fn secret_dir(id: &str) -> PathBuf {
    state_dir().join("secrets").join(id)
}
