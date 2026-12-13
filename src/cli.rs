//! Command-line entry: parses the mode and dispatches.

use lexopt::prelude::*;

const USAGE: &str = "\
service-manager — launchd/Docker service manager with a metrics, events and alerts hub

USAGE:
    service-manager <command> [options]

COMMANDS:
    version [--json]            Print version, target and build info
    launch <id> [--print]       Run service <id> as a child (macOS launchd jobs use this)
    help                        Show this help

Developer commands for the Phase 0 experiments live under `service-manager dev`.
Environment: SERVICE_MANAGER_LOG=error|warn|info|debug, SERVICE_MANAGER_STATE_DIR=<dir>.
";

pub fn run() -> i32 {
    match dispatch() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("service-manager: {e}");
            2
        }
    }
}

fn dispatch() -> Result<i32, lexopt::Error> {
    let mut p = lexopt::Parser::from_env();
    let cmd = match p.next()? {
        Some(Value(v)) => v.string()?,
        Some(Long("help") | Short('h')) | None => {
            print!("{USAGE}");
            return Ok(0);
        }
        Some(Long("version") | Short('V')) => "version".to_string(),
        Some(other) => return Err(other.unexpected()),
    };
    match cmd.as_str() {
        "help" => {
            print!("{USAGE}");
            Ok(0)
        }
        "version" => {
            let json = flag_only(&mut p, "json")?;
            print_version(json);
            Ok(0)
        }
        "launch" => {
            let mut id = None;
            let mut print = false;
            while let Some(a) = p.next()? {
                match a {
                    Long("print") => print = true,
                    Value(v) if id.is_none() => id = Some(v.string()?),
                    other => return Err(other.unexpected()),
                }
            }
            let id = id.ok_or("launch needs a service id")?;
            Ok(crate::launch::main(&id, print))
        }
        "dev" => crate::agent::dev::main(&mut p),
        "agent" => crate::agent::main(&mut p),
        "hub" => crate::hub::main(&mut p),
        "import-ams" | "cutover-from-ams" => crate::cutover::main(&cmd, &mut p),
        other => crate::ctl::main(other, &mut p),
    }
}

/// Accepts only `--<name>` (optional); returns whether it was given.
pub fn flag_only(p: &mut lexopt::Parser, name: &str) -> Result<bool, lexopt::Error> {
    let mut seen = false;
    while let Some(a) = p.next()? {
        match a {
            Long(n) if n == name => seen = true,
            other => return Err(other.unexpected()),
        }
    }
    Ok(seen)
}

pub fn target() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn print_version(json: bool) {
    let v = env!("CARGO_PKG_VERSION");
    let rev = option_env!("SERVICE_MANAGER_GIT_REV").unwrap_or("unknown");
    if json {
        println!(
            "{}",
            serde_json::json!({"name": "service-manager", "version": v, "git_rev": rev, "target": target()})
        );
    } else {
        println!("service-manager {v} ({rev}, {})", target());
    }
}
