//! `<state>/controller.toml` and `<state>/token`.
//!
//! ```toml
//! node = "mini"
//! hub = "http://service-manager-hub.tailc2559b.ts.net"
//! collect_interval_s = 10          # default 10
//! spool_max_bytes = 67108864       # default 64 MiB
//! # Optional (defaults shown):
//! # bin = "~/srv/bin/service-manager"            # ProgramArguments[0] of every service plist
//! # launch_agents_dir = "~/Library/LaunchAgents"
//! # logs_dir = "~/srv/logs"
//! # label_prefix = "app.lishuyu.service-manager"  # service label = <prefix>.<id>
//! # launchctl = "/bin/launchctl"                  # test seam
//! # [docker]
//! # socket = "/var/run/docker.sock"
//! # volume_roots = []      # host paths allowed as bind-mount sources
//! # devices = []           # device paths allowed in declarations
//! # cap_add = []           # capabilities a declaration may add (CapDrop is always ALL)
//! ```

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fsutil::expand_home;

pub const DEFAULT_LABEL_PREFIX: &str = "app.lishuyu.service-manager";
pub const DEFAULT_SPOOL_BYTES: u64 = 64 << 20;
/// Service ids the controller refuses because they collide with its own names.
pub const RESERVED_IDS: &[&str] = &["controller", "agent"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub node: String,
    pub hub: String,
    #[serde(default = "d10")]
    pub collect_interval_s: u64,
    #[serde(default = "dspool")]
    pub spool_max_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_agents_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launchctl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerConfig>,
}

fn d10() -> u64 {
    10
}
fn dspool() -> u64 {
    DEFAULT_SPOOL_BYTES
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct DockerConfig {
    pub socket: Option<String>,
    pub volume_roots: Vec<String>,
    pub devices: Vec<String>,
    pub cap_add: Vec<String>,
}

/// Resolved configuration used by the running controller.
#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // launchd-only fields
pub struct Config {
    pub node: String,
    pub hub: String,
    pub collect_interval_s: u64,
    pub spool_max_bytes: u64,
    pub state_dir: PathBuf,
    pub bin: PathBuf,
    pub launch_agents_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub label_prefix: String,
    pub launchctl: PathBuf,
    pub docker: DockerConfig,
    /// Whether launch must be told the state directory (it is not the default one).
    pub state_dir_env: bool,
}

pub fn default_bin() -> PathBuf {
    crate::paths::home().join("srv/bin/service-manager")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Config {
    pub fn load(path: &Path, state_dir: PathBuf) -> Result<Config, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let f: FileConfig = toml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::resolve(f, state_dir)
    }

    pub fn resolve(f: FileConfig, state_dir: PathBuf) -> Result<Config, String> {
        if f.node.is_empty() || !f.node.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(format!("node {:?}: use letters, digits, - and _", f.node));
        }
        super::hubclient::HubUrl::parse(&f.hub)?;
        if f.collect_interval_s == 0 || f.collect_interval_s > 3600 {
            return Err("collect_interval_s must be 1..=3600".into());
        }
        let label_prefix = f.label_prefix.unwrap_or_else(|| DEFAULT_LABEL_PREFIX.into());
        if label_prefix.is_empty() || label_prefix.contains('/') || label_prefix.ends_with('.') {
            return Err(format!("label_prefix {label_prefix:?} is not a reverse-DNS prefix"));
        }
        let default_state = default_state_dir();
        Ok(Config {
            node: f.node,
            hub: f.hub,
            collect_interval_s: f.collect_interval_s,
            spool_max_bytes: f.spool_max_bytes.max(64 << 10),
            state_dir_env: state_dir != default_state,
            state_dir,
            bin: f.bin.as_deref().map(expand_home).unwrap_or_else(default_bin),
            launch_agents_dir: f
                .launch_agents_dir
                .as_deref()
                .map(expand_home)
                .unwrap_or_else(|| crate::paths::home().join("Library/LaunchAgents")),
            logs_dir: f.logs_dir.as_deref().map(expand_home).unwrap_or_else(|| crate::paths::home().join("srv/logs")),
            label_prefix,
            launchctl: f.launchctl.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/bin/launchctl")),
            docker: f.docker.unwrap_or_default(),
        })
    }

    pub fn token_path(&self) -> PathBuf {
        self.state_dir.join("token")
    }

    /// Reads `<state>/token`; it must be owned by us and 0600.
    pub fn token(&self) -> Result<String, String> {
        let raw = super::fsutil::read_owner_only(&self.token_path())?;
        let t = String::from_utf8(raw).map_err(|_| "token is not UTF-8".to_string())?;
        let t = t.trim().to_string();
        if t.is_empty() || t.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err("token file is empty or contains whitespace/control characters".into());
        }
        Ok(t)
    }

    pub fn service_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("services").join(id)
    }
    pub fn secret_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("secrets").join(id)
    }
    pub fn spool_dir(&self) -> PathBuf {
        self.state_dir.join("spool")
    }
    pub fn service_logs(&self, id: &str) -> PathBuf {
        self.logs_dir.join(id)
    }
    pub fn label(&self, id: &str) -> String {
        format!("{}.{id}", self.label_prefix)
    }
    pub fn plist_path(&self, id: &str) -> PathBuf {
        self.launch_agents_dir.join(format!("{}.plist", self.label(id)))
    }
    /// The id behind one of our labels, or None for labels that are not ours.
    #[cfg(test)]
    pub fn id_of_label(&self, label: &str) -> Option<String> {
        let id = label.strip_prefix(&self.label_prefix)?.strip_prefix('.')?;
        (crate::util::valid_id(id) && !RESERVED_IDS.contains(&id)).then(|| id.to_string())
    }
    pub fn docker_socket(&self) -> PathBuf {
        self.docker
            .socket
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(crate::runtime::docker::DEFAULT_SOCK))
    }
}

/// The state directory `launch` uses when `SERVICE_MANAGER_STATE_DIR` is unset.
pub fn default_state_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::geteuid() } == 0 {
            return PathBuf::from("/var/lib/service-manager");
        }
        if let Some(x) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(x).join("service-manager");
        }
    }
    crate::paths::home().join(".local/state/service-manager")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_labels() {
        let f: FileConfig = toml::from_str("node = \"mini\"\nhub = \"http://100.114.202.12:8790\"\n").unwrap();
        let c = Config::resolve(f, PathBuf::from("/tmp/x")).unwrap();
        assert_eq!(c.collect_interval_s, 10);
        assert_eq!(c.spool_max_bytes, 64 << 20);
        assert_eq!(c.label("asr"), "app.lishuyu.service-manager.asr");
        assert_eq!(c.id_of_label("app.lishuyu.service-manager.asr").as_deref(), Some("asr"));
        assert_eq!(c.id_of_label("app.lishuyu.service-manager.controller"), None);
        assert_eq!(c.id_of_label("app.lishuyu.service-manager.agent"), None, "the pre-rename label is never a service");
        assert_eq!(c.id_of_label("app.lishuyu.service-manager.p0test.x"), None);
        assert_eq!(c.id_of_label("com.apple.Finder"), None);
        assert!(c.state_dir_env);
        assert!(toml::from_str::<FileConfig>("node = \"a\"\nhub = \"x\"\nbogus = 1\n").is_err());
        let bad: FileConfig = toml::from_str("node = \"a\"\nhub = \"ftp://x\"\n").unwrap();
        assert!(Config::resolve(bad, PathBuf::from("/tmp/x")).is_err());
    }
}
