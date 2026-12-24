//! AMS declarations (`<ams-state>/services/<id>/service.toml`) → service-manager declarations.
//!
//! Field set and defaults mirror AMS `src/ams/schema.py` at commit ec9baac (StartSpec, HealthSpec,
//! StopSpec, RestartSpec, LoggingSpec, LimitsSpec, RuntimeSpec, ServiceDecl; unknown keys are
//! rejected there and here).
//!
//! The environment reproduces what the AMS harness hands a service, in the same order
//! (AMS ec9baac):
//! - `src/ams/spawn.py` L61-79 `SpawnRequest.env()`:
//!   `PATH = ":".join((*path_prepend, "/usr/local/bin", "/usr/bin", "/bin"))`, `HOME = <root>`,
//!   `LANG = "C.UTF-8"`, `PYTHONUNBUFFERED = "1"`, `AMS_SERVICE_ID = <id>`,
//!   `AMS_DATA_DIR = <root>/data`; then `PORT_<name> = <port>` for every allocated port; then
//!   `extra_env` (L74); then the declared `[env]` with `${PORT_<name>}` expanded (L77-78;
//!   schema.py L498-516 `expand_ports`). argv is expanded the same way (spawn.py L58-59).
//! - `src/ams/secrets.py` L248-271 `make_extra_env_for`: `extra_env = runtime_env | secrets`, so
//!   secrets are exported by name after the runtime activation variables. service-manager's
//!   `launch` exports `exec.secrets` from its own store after `exec.env`; the schema
//!   (schema.py L364-386) forbids a name in both, so the result is identical.
//! - `src/ams/runtime.py` L474-506 `runtime_env`: `kind = "none"` adds nothing; `venv`/`uv` add
//!   `VIRTUAL_ENV = <venv>` and prepend `<venv>/bin` to PATH (`<root>/.venv`, or
//!   `<workdir>/.venv` with `runtime.sync`). pnpm/bun/nix depend on the harness's tool store and
//!   are reported as not importable (every service on mini is `kind = "none"`).
//! - `src/ams/spawn.py` L49-52: a relative `start.workdir` is relative to the service root.
//! - Ports: `src/ams/ports.py` L149-198 `PortAllocator.allocate`: a fixed request is used as is;
//!   `0` takes the persisted assignment from `<ams-state>/state/ports.json` (`{"ports": {id: {name: port}}}`).
//!
//! The service root moves from `<ams-state>/services/<id>/root` to `~/srv/var/<id>` at cutover
//! (a symlink stays at the old path), so HOME, AMS_DATA_DIR and a relative workdir point there.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::spec::{Desired, Exec, HealthCheck, LaunchdOpts, LogOpts, Restart, RuntimeKind, ServiceSpec, StopOpts};

/// AMS services that are retired at cutover and not imported (plan.md §2).
pub const RETIRED: &[&str] = &["intake", "journal-gate", "ams-watch", "ams-log-rotate", "service-ops"];
/// Imported with `desired = "stopped"`: present on disk but not running under AMS.
pub const IMPORT_STOPPED: &[&str] = &["global-awareness"];
/// Cutover order (plan.md "切换" step 3); anything else imported follows alphabetically.
pub const ORDER: &[&str] = &[
    "orm-tile-cache",
    "meme-wiki",
    "openwrt-dsh-watch",
    "kaorou-cookies",
    "kaorou-potoken",
    "digest-llm",
    "asr",
    "bili-svc",
    "autocut-worker",
    "kaorou-api",
    "kaorou-daemon",
];

/// Accepts TOML integers and floats (AMS declares these as `float`).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Num {
    I(i64),
    F(f64),
}

impl Num {
    pub fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }
    /// Whole seconds, rounded up, at least `min`.
    pub fn ceil_u32(self, min: u32) -> u32 {
        let v = self.f().ceil();
        if v.is_nan() || v < min as f64 { min } else if v > u32::MAX as f64 { u32::MAX } else { v as u32 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsStart {
    pub argv: Vec<String>,
    #[serde(default = "dot")]
    pub workdir: String,
}
fn dot() -> String {
    ".".into()
}

/// Every AMS key is listed so unknown keys are still rejected; only `kind` and `sync` matter here.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsRuntime {
    #[serde(default = "none")]
    pub kind: String,
    pub python: Option<String>,
    pub node: Option<String>,
    pub requirements: Option<String>,
    #[serde(default)]
    pub sync: bool,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub nix_packages: Vec<String>,
    pub pnpm: Option<String>,
    #[serde(default)]
    pub build: Vec<String>,
}
fn none() -> String {
    "none".into()
}
impl Default for AmsRuntime {
    fn default() -> Self {
        AmsRuntime { kind: none(), python: None, node: None, requirements: None, sync: false, packages: vec![], nix_packages: vec![], pnpm: None, build: vec![] }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsHealth {
    #[serde(default = "none")]
    pub kind: String,
    pub port: Option<String>,
    #[serde(default = "slash")]
    pub path: String,
    pub pattern: Option<String>,
    #[serde(default = "n10")]
    pub interval_s: Num,
    #[serde(default = "n5")]
    pub timeout_s: Num,
    #[serde(default = "n30")]
    pub start_period_s: Num,
}
fn slash() -> String {
    "/".into()
}
fn n10() -> Num {
    Num::F(10.0)
}
fn n5() -> Num {
    Num::F(5.0)
}
fn n30() -> Num {
    Num::F(30.0)
}
impl Default for AmsHealth {
    fn default() -> Self {
        AmsHealth { kind: none(), port: None, path: slash(), pattern: None, interval_s: n10(), timeout_s: n5(), start_period_s: n30() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsStop {
    #[serde(default = "sigterm")]
    pub signal: String,
    #[serde(default = "n10")]
    pub timeout_s: Num,
}
fn sigterm() -> String {
    "SIGTERM".into()
}
impl Default for AmsStop {
    fn default() -> Self {
        AmsStop { signal: sigterm(), timeout_s: n10() }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsLimits {
    pub memory_max: Option<String>,
    pub cpu_max: Option<String>,
    pub pids_max: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsRestart {
    #[serde(default = "on_failure")]
    pub policy: String,
    #[serde(default = "five")]
    pub max_retries: i64,
    #[serde(default = "n1")]
    pub backoff_s: Num,
    #[serde(default = "n60")]
    pub backoff_max_s: Num,
}
fn on_failure() -> String {
    "on-failure".into()
}
fn five() -> i64 {
    5
}
fn n1() -> Num {
    Num::F(1.0)
}
fn n60() -> Num {
    Num::F(60.0)
}
impl Default for AmsRestart {
    fn default() -> Self {
        AmsRestart { policy: on_failure(), max_retries: 5, backoff_s: n1(), backoff_max_s: n60() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsLogging {
    #[serde(default = "auto")]
    pub format: String,
}
fn auto() -> String {
    "auto".into()
}
impl Default for AmsLogging {
    fn default() -> Self {
        AmsLogging { format: auto() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmsDecl {
    pub id: String,
    pub start: AmsStart,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: BTreeMap<String, i64>,
    #[serde(default)]
    pub runtime: AmsRuntime,
    #[serde(default)]
    pub health: AmsHealth,
    #[serde(default)]
    pub stop: AmsStop,
    #[serde(default)]
    pub limits: AmsLimits,
    #[serde(default)]
    pub restart: AmsRestart,
    #[serde(default)]
    pub logging: AmsLogging,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

pub fn load_decl(path: &Path) -> Result<AmsDecl, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.to_string().trim()))
}

/// `<ams-state>/state/ports.json` → id → name → port. Missing file = no assignments.
pub fn load_ports(ams_state: &Path) -> Result<BTreeMap<String, BTreeMap<String, u16>>, String> {
    let p = ams_state.join("state/ports.json");
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    #[derive(Deserialize)]
    struct F {
        #[serde(default)]
        ports: BTreeMap<String, BTreeMap<String, u16>>,
    }
    let f: F = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(f.ports)
}

/// Replaces `${PORT_<name>}` like AMS `expand_ports` (schema.py L509-516).
pub fn expand_ports(text: &str, ports: &BTreeMap<String, u16>) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("${PORT_") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 7..];
        let end = after.find('}');
        let name = end.map(|e| &after[..e]);
        match name {
            Some(n) if !n.is_empty() && n.as_bytes()[0].is_ascii_lowercase() && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') => {
                let port = ports.get(n).ok_or_else(|| format!("${{PORT_{n}}} is used but ports.{n} has no port"))?;
                out.push_str(&port.to_string());
                rest = &after[n.len() + 1..];
            }
            _ => {
                // Not a port reference in AMS's grammar: kept literally.
                out.push_str("${PORT_");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub field: String,
    pub ams: String,
    pub service_manager: String,
    /// same | mapped | warn | error
    pub level: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Parity {
    pub id: String,
    /// imported | retired | error
    pub status: String,
    pub desired: String,
    pub file: Option<String>,
    pub ams_root: String,
    pub ams_root_exists: bool,
    pub new_home: String,
    pub ports: BTreeMap<String, u16>,
    pub env_names: Vec<String>,
    pub secrets_present: Vec<String>,
    pub secrets_missing: Vec<String>,
    pub items: Vec<Item>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Paths the conversion needs.
pub struct Ctx<'a> {
    pub node: &'a str,
    pub ams_state: &'a Path,
    pub var_root: &'a Path,
}

fn item(field: &str, ams: impl Into<String>, sm: impl Into<String>, level: &str, note: impl Into<String>) -> Item {
    Item { field: field.into(), ams: ams.into(), service_manager: sm.into(), level: level.into(), note: note.into() }
}

fn clean_join(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::CurDir => {}
            other => p.push(other.as_os_str()),
        }
    }
    p
}

/// The environment AMS would give the service, with the root at `home` (see module docs).
pub fn ams_env(
    decl: &AmsDecl,
    home: &Path,
    workdir: &Path,
    ports: &BTreeMap<String, u16>,
) -> Result<BTreeMap<String, String>, String> {
    let (extra, prepend): (BTreeMap<String, String>, Vec<String>) = match decl.runtime.kind.as_str() {
        "none" => (BTreeMap::new(), vec![]),
        "venv" | "uv" => {
            let venv = if decl.runtime.sync { workdir.join(".venv") } else { home.join(".venv") };
            let v = venv.display().to_string();
            (BTreeMap::from([("VIRTUAL_ENV".to_string(), v.clone())]), vec![format!("{v}/bin")])
        }
        k => return Err(format!("runtime.kind = {k:?} needs AMS's tool store (PNPM_HOME/BUN_INSTALL); translate this service by hand")),
    };
    let mut path: Vec<String> = prepend;
    path.extend(["/usr/local/bin", "/usr/bin", "/bin"].map(String::from));
    let mut env = BTreeMap::new();
    env.insert("PATH".to_string(), path.join(":"));
    env.insert("HOME".to_string(), home.display().to_string());
    env.insert("LANG".to_string(), "C.UTF-8".to_string());
    env.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
    env.insert("AMS_SERVICE_ID".to_string(), decl.id.clone());
    env.insert("AMS_DATA_DIR".to_string(), home.join("data").display().to_string());
    for (name, port) in ports {
        env.insert(format!("PORT_{name}"), port.to_string());
    }
    env.extend(extra);
    for (k, v) in &decl.env {
        env.insert(k.clone(), expand_ports(v, ports)?);
    }
    Ok(env)
}

/// Converts one AMS declaration. Returns the spec (None when the service cannot be imported)
/// and the parity report.
pub fn convert(decl: &AmsDecl, assigned: Option<&BTreeMap<String, u16>>, ctx: &Ctx) -> (Option<ServiceSpec>, Parity) {
    let id = decl.id.clone();
    let home = ctx.var_root.join(&id);
    let ams_root = ctx.ams_state.join("services").join(&id).join("root");
    let mut r = Parity {
        id: id.clone(),
        status: "imported".into(),
        desired: if IMPORT_STOPPED.contains(&id.as_str()) { "stopped".into() } else { "running".into() },
        file: None,
        ams_root: ams_root.display().to_string(),
        ams_root_exists: std::fs::symlink_metadata(&ams_root).is_ok(),
        new_home: home.display().to_string(),
        ports: BTreeMap::new(),
        env_names: vec![],
        secrets_present: vec![],
        secrets_missing: vec![],
        items: vec![],
        errors: vec![],
        warnings: vec![],
    };
    if !crate::util::valid_id(&id) {
        r.errors.push(format!("id {id:?} is not a valid service id"));
    }

    // Ports: fixed request wins; 0 = the persisted assignment.
    for (name, req) in &decl.ports {
        let got = assigned.and_then(|a| a.get(name)).copied();
        let port = if *req != 0 {
            if let Some(g) = got.filter(|g| *g as i64 != *req) {
                r.warnings.push(format!("ports.{name}: declared {req} but ports.json says {g}; using {req} like AMS"));
            }
            u16::try_from(*req).ok()
        } else {
            got
        };
        match port {
            Some(p) => {
                r.ports.insert(name.clone(), p);
            }
            None => r.errors.push(format!("ports.{name} = {req}: no allocated port in state/ports.json; set a fixed port in the AMS declaration first")),
        }
    }
    let ports_s = r.ports.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    if !decl.ports.is_empty() {
        r.items.push(item("ports", format!("{:?}", decl.ports), ports_s.clone(), "mapped", "allocated ports are fixed from now on (env PORT_<name>)"));
    }

    // Workdir.
    let workdir = if decl.start.workdir.starts_with('/') { PathBuf::from(&decl.start.workdir) } else { clean_join(&home, &decl.start.workdir) };
    r.items.push(item(
        "workdir",
        decl.start.workdir.clone(),
        workdir.display().to_string(),
        if decl.start.workdir.starts_with('/') { "same" } else { "mapped" },
        if decl.start.workdir.starts_with('/') { "" } else { "relative to the service root, which moves to ~/srv/var/<id>" },
    ));

    // argv.
    let argv: Vec<String> = match decl.start.argv.iter().map(|a| expand_ports(a, &r.ports)).collect() {
        Ok(v) => v,
        Err(e) => {
            r.errors.push(format!("start.argv: {e}"));
            decl.start.argv.clone()
        }
    };
    if argv.is_empty() {
        r.errors.push("start.argv is empty".into());
    }
    r.items.push(item("argv", decl.start.argv.join(" "), argv.join(" "), if argv == decl.start.argv { "same" } else { "mapped" }, ""));

    // Environment.
    let env = match ams_env(decl, &home, &workdir, &r.ports) {
        Ok(e) => e,
        Err(e) => {
            r.errors.push(e);
            BTreeMap::new()
        }
    };
    r.env_names = env.keys().cloned().collect();
    r.items.push(item("env", format!("{} declared", decl.env.len()), format!("{} total: {}", env.len(), r.env_names.join(" ")), "mapped", "harness variables reproduced (spawn.py SpawnRequest.env)"));
    if decl.runtime.kind != "none" {
        r.items.push(item("runtime", decl.runtime.kind.clone(), "VIRTUAL_ENV + PATH", "mapped", "provisioning is not repeated; the existing venv under the root is reused"));
    }

    // Secrets: names only; presence by file metadata, never contents.
    for s in &decl.secrets {
        if !crate::launch::valid_secret_name(s) {
            r.errors.push(format!("secret {s:?}: service-manager secret names are ^[A-Z_][A-Z0-9_]*$; rename it in AMS first"));
        }
        let f = ctx.ams_state.join("secrets").join(&id).join(s);
        match std::fs::metadata(&f) {
            Ok(m) if m.is_file() && m.len() > 0 => r.secrets_present.push(s.clone()),
            _ => r.secrets_missing.push(s.clone()),
        }
    }
    if !r.secrets_missing.is_empty() {
        r.warnings.push(format!("secrets without a value in AMS: {}", r.secrets_missing.join(", ")));
    }

    // Health.
    let mut health = Vec::new();
    let h = &decl.health;
    let interval = h.interval_s.ceil_u32(1);
    let timeout = h.timeout_s.ceil_u32(1);
    let grace = h.start_period_s.ceil_u32(0);
    match h.kind.as_str() {
        "none" => r.items.push(item("health", "none", "none", "same", "")),
        "http" | "tcp" => match h.port.as_ref().and_then(|p| r.ports.get(p)) {
            Some(port) => {
                let target = if h.kind == "http" {
                    let path = if h.path.starts_with('/') { h.path.clone() } else { format!("/{}", h.path) };
                    format!("http://127.0.0.1:{port}{path}")
                } else {
                    format!("127.0.0.1:{port}")
                };
                r.items.push(item(
                    "health",
                    format!("{} port={} path={} interval={}s timeout={}s start_period={}s", h.kind, h.port.clone().unwrap_or_default(), h.path, h.interval_s.f(), h.timeout_s.f(), h.start_period_s.f()),
                    format!("{} {target} interval={interval}s timeout={timeout}s start_grace={grace}s", h.kind),
                    "mapped",
                    "2xx/3xx is healthy in both",
                ));
                health.push(HealthCheck {
                    kind: h.kind.clone(),
                    target: Some(target),
                    argv: vec![],
                    expect: "200-399".into(),
                    interval_s: interval,
                    timeout_s: timeout,
                    failure_threshold: 3,
                    recovery_threshold: 1,
                    start_grace_s: grace,
                });
            }
            None => r.errors.push(format!("health.port {:?} has no port", h.port)),
        },
        "log" => {
            r.warnings.push("health.kind = \"log\" (readiness regex) has no equivalent; the service is imported without a health check".into());
            r.items.push(item("health", format!("log {:?}", h.pattern), "none", "warn", "readiness by log pattern is not supported"));
        }
        k => r.errors.push(format!("health.kind {k:?} unknown")),
    }

    // Restart.
    let restart = match decl.restart.policy.as_str() {
        "always" => Restart::Always,
        "on-failure" => Restart::OnFailure,
        "never" => Restart::Never,
        p => {
            r.errors.push(format!("restart.policy {p:?} unknown"));
            Restart::Always
        }
    };
    let throttle = decl.restart.backoff_s.ceil_u32(1);
    r.items.push(item(
        "restart",
        format!("{} backoff {}–{} s, max_retries {}", decl.restart.policy, decl.restart.backoff_s.f(), decl.restart.backoff_max_s.f(), decl.restart.max_retries),
        format!("KeepAlive={} ThrottleInterval={throttle}s", decl.restart.policy),
        "mapped",
        "launchd retries at a fixed interval and never gives up; the crash-loop alert replaces AMS's give-up escalation",
    ));

    // Stop.
    let stop_timeout = decl.stop.timeout_s.ceil_u32(1);
    let sig_note = if decl.stop.signal == "SIGTERM" { String::new() } else { format!("AMS sent {}; launch forwards SIGTERM", decl.stop.signal) };
    if !sig_note.is_empty() {
        r.warnings.push(format!("stop.signal: {sig_note}"));
    }
    r.items.push(item(
        "stop",
        format!("{} {} s", decl.stop.signal, decl.stop.timeout_s.f()),
        format!("SIGTERM, ExitTimeOut {stop_timeout} s (launch kills the group at {} s)", stop_timeout.saturating_sub(1)),
        if sig_note.is_empty() { "mapped" } else { "warn" },
        sig_note,
    ));

    // Limits, logging, depends_on.
    if decl.limits.memory_max.is_some() || decl.limits.cpu_max.is_some() || decl.limits.pids_max.is_some() {
        r.warnings.push("limits are not enforced under launchd (no cgroups on macOS)".into());
        r.items.push(item("limits", format!("{:?}", decl.limits), "none", "warn", "launchd has no memory/CPU/pid limits"));
    }
    r.items.push(item("logging", decl.logging.format.clone(), format!("logs.format = {:?}, ~/srv/logs/{id}/{{stdout,stderr}}.log", decl.logging.format), "mapped", ""));
    if !decl.depends_on.is_empty() {
        r.warnings.push(format!("depends_on {:?}: informational only (launchd has no start ordering)", decl.depends_on));
    }
    r.items.push(item("tcc", "inherited from tcc-host", "[\"fda\"]", "mapped", "every AMS service ran under the FDA launcher"));

    if !r.errors.is_empty() {
        r.status = "error".into();
        return (None, r);
    }
    let mut labels = BTreeMap::from([("imported-from".to_string(), "ams".to_string())]);
    if !ports_s.is_empty() {
        labels.insert("ams.ports".into(), ports_s);
    }
    let spec = ServiceSpec {
        id: id.clone(),
        node: ctx.node.to_string(),
        description: decl.name.clone(),
        runtime: RuntimeKind::Launchd,
        desired: if r.desired == "stopped" { Desired::Stopped } else { Desired::Running },
        exec: Exec { argv, workdir: Some(workdir.display().to_string()), env, secrets: decl.secrets.clone() },
        launchd: LaunchdOpts { restart, throttle_s: throttle, stop_timeout_s: stop_timeout, process_type: "Standard".into() },
        health,
        logs: LogOpts { format: decl.logging.format.clone(), ..LogOpts::default() },
        stop: StopOpts::default(),
        tcc: vec!["fda".into()],
        docker: Default::default(),
        schedule: None,
        depends_on: decl.depends_on.clone(),
        labels,
    };
    if let Err(e) = spec.validate() {
        r.errors.push(e);
        r.status = "error".into();
        return (None, r);
    }
    (Some(spec), r)
}

/// Ports recorded by `import-ams` in the `ams.ports` label (`name=port,...`).
pub fn spec_ports(spec: &ServiceSpec) -> Vec<(String, u16)> {
    spec.labels
        .get("ams.ports")
        .map(|s| s.split(',').filter_map(|kv| kv.split_once('=')).filter_map(|(k, v)| v.parse().ok().map(|p| (k.to_string(), p))).collect())
        .unwrap_or_default()
}

/// Cutover order for a set of ids: plan.md order first, then the rest alphabetically.
pub fn ordered(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ORDER.iter().filter(|o| ids.iter().any(|i| i == *o)).map(|s| s.to_string()).collect();
    let mut rest: Vec<String> = ids.iter().filter(|i| !ORDER.contains(&i.as_str())).cloned().collect();
    rest.sort();
    out.extend(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_expansion() {
        let p = BTreeMap::from([("main".to_string(), 8099u16), ("admin_2".to_string(), 9000)]);
        assert_eq!(expand_ports("--port=${PORT_main} ${PORT_admin_2}", &p).unwrap(), "--port=8099 9000");
        assert_eq!(expand_ports("${PORT_Main} $PORT_main ${HOME}", &p).unwrap(), "${PORT_Main} $PORT_main ${HOME}");
        assert!(expand_ports("${PORT_x}", &p).is_err());
    }

    #[test]
    fn ordering() {
        let ids: Vec<String> = ["zeta", "asr", "orm-tile-cache", "alpha"].iter().map(|s| s.to_string()).collect();
        assert_eq!(ordered(&ids), vec!["orm-tile-cache", "asr", "alpha", "zeta"]);
    }
}
