//! `service-manager agent`: per-node collector, runtime adapter and source runner.
//! Owner: agent-core (launchd runtime, spool, push loop, commands) and agent-sources (sources/).
//!
//! Layout (agent-core):
//! - `run`: the process (current-thread tokio + LocalSet) and its tasks
//! - `core`: shared state, transitions → events, snapshot, declaration cache
//! - `push`: collector + pusher (spool, hello, need_schema, backoff) + spec resync
//! - `commands`: long poll, execution, results; `ops`: apply/remove/start/stop/restart dispatch
//! - `rt_launchd` (macOS) / `rt_docker`: runtime orchestration over `runtime::{launchd,docker,container}`
//! - `spool`, `logs`, `procs`, `hubclient`, `config`, `fsutil`: building blocks

pub mod commands;
pub mod config;
pub mod core;
pub mod dev;
pub mod fsutil;
pub mod hubclient;
pub mod logs;
pub mod ops;
pub mod procs;
pub mod push;
pub mod rt_docker;
#[cfg(target_os = "macos")]
pub mod rt_launchd;
pub mod run;
pub mod sources;
pub mod spool;

use std::io::Read;
use std::path::PathBuf;

use lexopt::prelude::*;

use crate::log;
use crate::util::{ERROR, INFO};

const USAGE: &str = "\
service-manager agent [--config FILE] [--state DIR]
    Run the node agent. Config: <state>/agent.toml; token: <state>/token (0600, owned by us).

service-manager agent install --hub URL --node NAME [--bin PATH] [--state DIR]
                              [--launch-agents-dir DIR] [--logs-dir DIR] [--no-load] < token
    Write <state>/agent.toml and <state>/token (token read from stdin; empty stdin keeps an
    existing token). On macOS also write and load the LaunchAgent
    app.lishuyu.service-manager.agent (ProgramArguments [bin, agent]).
";

pub fn main(p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let mut config: Option<PathBuf> = None;
    let mut state: Option<PathBuf> = None;
    let mut install = false;
    let (mut hub, mut node, mut bin, mut la_dir, mut logs_dir, mut no_load) = (None, None, None, None, None, false);
    while let Some(a) = p.next()? {
        match a {
            Value(v) if v == "install" && !install => install = true,
            Long("config") => config = Some(p.value()?.into()),
            Long("state") => state = Some(p.value()?.into()),
            Long("hub") if install => hub = Some(p.value()?.string()?),
            Long("node") if install => node = Some(p.value()?.string()?),
            Long("bin") if install => bin = Some(p.value()?.string()?),
            Long("launch-agents-dir") if install => la_dir = Some(p.value()?.string()?),
            Long("logs-dir") if install => logs_dir = Some(p.value()?.string()?),
            Long("no-load") if install => no_load = true,
            Long("help") | Short('h') => {
                print!("{USAGE}");
                return Ok(0);
            }
            other => return Err(other.unexpected()),
        }
    }
    let state = state.unwrap_or_else(crate::paths::state_dir);
    if install {
        let hub = hub.ok_or("install needs --hub URL")?;
        let node = node.ok_or("install needs --node NAME")?;
        return Ok(install_agent(state, hub, node, bin, la_dir, logs_dir, no_load));
    }
    let path = config.unwrap_or_else(|| state.join("agent.toml"));
    let cfg = match config::Config::load(&path, state) {
        Ok(c) => c,
        Err(e) => {
            log!(ERROR, "agent", "{e}");
            return Ok(78);
        }
    };
    let token = match cfg.token() {
        Ok(t) => t,
        Err(e) => {
            log!(ERROR, "agent", "token: {e}");
            return Ok(78);
        }
    };
    Ok(run::run(cfg, token))
}

fn install_agent(state: PathBuf, hub: String, node: String, bin: Option<String>, la_dir: Option<String>, logs_dir: Option<String>, no_load: bool) -> i32 {
    let fail = |m: String| {
        log!(ERROR, "install", "{m}");
        78
    };
    let path = state.join("agent.toml");
    let mut f: config::FileConfig = match std::fs::read_to_string(&path) {
        Ok(s) => match toml::from_str(&s) {
            Ok(f) => f,
            Err(e) => return fail(format!("{}: {e}", path.display())),
        },
        Err(_) => config::FileConfig {
            node: String::new(),
            hub: String::new(),
            collect_interval_s: 10,
            spool_max_bytes: config::DEFAULT_SPOOL_BYTES,
            bin: None,
            launch_agents_dir: None,
            logs_dir: None,
            label_prefix: None,
            launchctl: None,
            docker: None,
        },
    };
    f.node = node;
    f.hub = hub;
    if bin.is_some() {
        f.bin = bin;
    }
    if la_dir.is_some() {
        f.launch_agents_dir = la_dir;
    }
    if logs_dir.is_some() {
        f.logs_dir = logs_dir;
    }
    let cfg = match config::Config::resolve(f.clone(), state.clone()) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    if let Err(e) = fsutil::mkdir_private(&state) {
        return fail(format!("{}: {e}", state.display()));
    }
    let text = match toml::to_string(&f) {
        Ok(t) => t,
        Err(e) => return fail(e.to_string()),
    };
    if let Err(e) = fsutil::write_atomic(&path, text.as_bytes(), 0o600) {
        return fail(format!("{}: {e}", path.display()));
    }
    let mut tok = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut tok) {
        return fail(format!("reading the token from stdin: {e}"));
    }
    let tok = tok.trim();
    if tok.is_empty() {
        if cfg.token().is_err() {
            return fail("no token on stdin and no valid existing token file".into());
        }
        log!(INFO, "install", "kept the existing token");
    } else if let Err(e) = fsutil::write_atomic(&cfg.token_path(), tok.as_bytes(), 0o600) {
        return fail(format!("{}: {e}", cfg.token_path().display()));
    }
    log!(INFO, "install", "wrote {} and {}", path.display(), cfg.token_path().display());
    #[cfg(target_os = "macos")]
    {
        install_launch_agent(&cfg, no_load)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = no_load;
        log!(INFO, "install", "Linux/OpenWrt: start `{} agent` from the systemd/procd unit", cfg.bin.display());
        0
    }
}

#[cfg(target_os = "macos")]
fn install_launch_agent(cfg: &config::Config, no_load: bool) -> i32 {
    let label = format!("{}.agent", cfg.label_prefix);
    let log_dir = cfg.logs_dir.join("agent");
    let plist = cfg.launch_agents_dir.join(format!("{label}.plist"));
    let body = crate::runtime::launchd::agent_plist(&label, &cfg.bin, &log_dir.join("agent.log"), cfg.state_dir_env.then_some(cfg.state_dir.as_path()));
    let res = (|| -> std::io::Result<()> {
        fsutil::mkdir(&log_dir)?;
        fsutil::mkdir(&cfg.launch_agents_dir)?;
        fsutil::write_atomic(&plist, body.as_bytes(), 0o644)
    })();
    if let Err(e) = res {
        log!(ERROR, "install", "{}: {e}", plist.display());
        return 73;
    }
    log!(INFO, "install", "wrote {}", plist.display());
    if no_load {
        return 0;
    }
    let lc = crate::runtime::launchd::Launchctl::new(cfg.launchctl.clone(), &cfg.label_prefix);
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            log!(ERROR, "install", "{e}");
            return 71;
        }
    };
    let r: Result<(), String> = rt.block_on(async {
        if let Some(info) = lc.print(&label).await? {
            // Reinstall: replace the running agent (services keep running; launchd owns them).
            lc.bootout(&label).await?;
            if let Some(pid) = info.pid {
                ops::wait_gone(pid, None, std::time::Duration::from_secs(15)).await;
            }
            for _ in 0..50 {
                if lc.print(&label).await?.is_none() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        lc.enable(&label).await?;
        lc.bootstrap(&label, &plist).await
    });
    match r {
        Ok(()) => {
            log!(INFO, "install", "{label} loaded");
            0
        }
        Err(e) => {
            log!(ERROR, "install", "{e}");
            1
        }
    }
}
