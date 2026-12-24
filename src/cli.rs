//! Command-line entry: parses the mode and dispatches.

use lexopt::prelude::*;

const USAGE: &str = "\
service-manager — launchd/Docker service manager with a metrics, events and alerts hub

USAGE:
    service-manager <command> [options]

COMMANDS (hub; every one takes --json, --hub URL, --timeout S):
    state                       Global summary as JSON (start here)
    status                      Nodes, services and active alerts as tables
    nodes                       Nodes: connectivity, freshness, controller version
    services [--node N]         Services: desired, runtime state, health, restarts
    start|stop|restart <id>     Operate a service (token scope operate:<id>); start on a scheduled job runs it now
    logs <id> [--tail N] [--since 30m] [--grep RE]
    events [-f] [--after SEQ] [--type T] [--node N] [--service S] [--min-severity L] [--limit N]
                                -f follows (long poll), resumes after the last printed seq;
                                a 410 restarts from the latest seq with a notice
                                (--json: {\"notice\":\"cursor_expired\",...} line on stdout)
    alerts [--state firing]     Alerts; `ack <fingerprint>` acknowledges one
    silence add <node=..,service=..,rule=..> <30m> <reason> | silence list | silence rm <id>
    apply -f <file|dir> [--dry-run]
                                Send declarations (TOML/JSON), validated locally first
    rm <id>                     Remove a service declaration (the controller unloads it)
    secret set <id> <NAME>      Value from stdin only, never argv
    secret check <id> [--local [--decl FILE]]
    metrics <node> <series> [--since 6h] [--step 5m] | metrics <node> --catalog
    processes <node> [--sort memory|cpu] [--limit N]
    doctor [--offline]          Local checks: binary, signature, FDA, controller, token, hub, clock

COMMANDS (local):
    import-ams [--ams-state ~/srv/.ams] [--out DIR] [--node mini] [--copy-secrets]
                                AMS declarations → service-manager declarations + parity report
    cutover-from-ams [--dry-run] [--only ID,..] [--rollback] [--offline] [--decls DIR]
                     [--gate-timeout S] [--skip-check codesign|fda|controller|ports] [--label-prefix P]
                     [--ams-labels L,..] [--ams-bin PATH]
                                Move mini's services from AMS to launchd (journal: <state>/cutover.json)
    controller [--config FILE] [--state DIR]
                                Run the node controller (launchd/systemd/procd start this)
    controller install --hub URL --node NAME < token
                                Write controller.toml and token (0600); on macOS also load the
                                LaunchAgent app.lishuyu.service-manager.controller
                                (boots out and removes the old app.lishuyu.service-manager.agent)
    hub [--listen ADDR:PORT ..] [--data DIR] [--sinks log|dsh,notify,log] [--rules FILE]
                                Run the hub; `hub token create|list|revoke` manages tokens
    version [--json]            Print version, target and build info
    launch <id> [--print]       Run service <id> as a child (macOS launchd jobs use this)
    help                        Show this help

Hub URL: --hub, SERVICE_MANAGER_HUB, or `hub = \"http://<host>:8790\"` in <state>/cli.toml.
Token: SERVICE_MANAGER_TOKEN or <state>/cli-token (0600).
Exit codes: 0 ok, 1 operation failed, 2 usage/configuration, 3 hub unreachable.
With --json, errors are {\"ok\":false,\"error\":{kind,message,hint,status}} on stdout.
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
        "dev" => crate::controller::dev::main(&mut p),
        "controller" => crate::controller::main(&mut p),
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
