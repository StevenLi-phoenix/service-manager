//! Commands from the hub: long poll `/v1/controller/commands`, execute each one in its own task,
//! post a `CommandResult`. Expired commands are answered `expired` without running. The
//! cursor (last command id seen) is persisted so a restarted controller does not re-run commands.

use std::rc::Rc;
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use super::core::{CachedNode, Core};
use super::fsutil::{mkdir_private, write_atomic};
use super::hubclient::{Backoff, HubClient, HubError};
use super::ops::{self, OpError};
use crate::log;
use crate::model::proto::{Command, CommandBody, CommandResult};
use crate::model::spec::RuntimeKind;
use crate::util::{INFO, WARN, now_ms};

fn kind(b: &CommandBody) -> String {
    serde_json::to_value(b).ok().and_then(|v| v["kind"].as_str().map(str::to_string)).unwrap_or_default()
}

fn result(id: i64, r: Result<Value, OpError>) -> CommandResult {
    match r {
        Ok(output) => CommandResult { id, status: "ok".into(), message: None, output },
        Err(e) => CommandResult { id, status: e.status.into(), message: Some(e.msg), output: Value::Null },
    }
}

fn need_id(id: &str) -> Result<(), OpError> {
    if crate::util::valid_id(id) { Ok(()) } else { Err(OpError::rejected(format!("invalid service id {id:?}"))) }
}

/// Runs one command and returns its result (never panics on input).
pub async fn execute(core: &Rc<Core>, cmd: Command) -> CommandResult {
    let t0 = std::time::Instant::now();
    let k = kind(&cmd.body);
    if cmd.expires_at_ms < now_ms() {
        log!(WARN, "command", "{} {k}: expired at {}; not executed", cmd.id, crate::util::rfc3339(cmd.expires_at_ms));
        return CommandResult { id: cmd.id, status: "expired".into(), message: Some("expired before it reached the controller".into()), output: Value::Null };
    }
    log!(INFO, "command", "{} {k}: start{}", cmd.id, cmd.operation.as_deref().map(|o| format!(" (operation {o})")).unwrap_or_default());
    let r = run(core, cmd.body).await;
    let res = result(cmd.id, r);
    log!(INFO, "command", "{} {k}: {} in {} ms{}", cmd.id, res.status, t0.elapsed().as_millis(), res.message.as_deref().map(|m| format!(": {m}")).unwrap_or_default());
    res
}

async fn run(core: &Rc<Core>, body: CommandBody) -> Result<Value, OpError> {
    match body {
        CommandBody::ApplyService { spec, revision } => ops::apply(core, spec, revision).await,
        CommandBody::RemoveService { id } => {
            need_id(&id)?;
            ops::remove(core, &id).await
        }
        CommandBody::ApplyNode { spec, revision } => {
            if spec.node != core.cfg.node {
                return Err(OpError::rejected(format!("node declaration is for {:?}, this is {:?}", spec.node, core.cfg.node)));
            }
            mkdir_private(&core.cfg.state_dir)?;
            let c = CachedNode { spec: spec.clone(), revision };
            write_atomic(&core.cfg.state_dir.join("node.json"), &serde_json::to_vec_pretty(&c).map_err(|e| e.to_string())?, 0o600)?;
            core.sources.borrow_mut().apply_node(&spec);
            *core.node_spec.borrow_mut() = Some((spec.clone(), revision));
            Ok(json!({"revision": revision, "sources": spec.sources.len()}))
        }
        CommandBody::Start { id } => {
            need_id(&id)?;
            ops::start(core, &id).await
        }
        CommandBody::Stop { id } => {
            need_id(&id)?;
            ops::stop(core, &id).await
        }
        CommandBody::Restart { id } => {
            need_id(&id)?;
            ops::restart(core, &id).await
        }
        CommandBody::Logs { id, tail, since_ms, grep, max_bytes } => {
            need_id(&id)?;
            let q = super::logs::Query { tail: tail.max(1) as usize, since_ms, grep, max_bytes: (max_bytes as usize).clamp(256, 4 << 20) };
            match core.runtime_of(&id) {
                Some(RuntimeKind::Docker) => super::rt_docker::logs(core, &id, &q).await,
                Some(RuntimeKind::Launchd) => {
                    let keep = core.spec_of(&id).map(|s| s.logs.keep).unwrap_or(2);
                    let dir = core.cfg.service_logs(&id);
                    let chunk = tokio::task::spawn_blocking(move || super::logs::query(&dir, keep, &q)).await.map_err(|e| e.to_string())?;
                    Ok(serde_json::to_value(chunk).unwrap_or_default())
                }
                None => Err(OpError::rejected(format!("{id} is not managed on this node"))),
            }
        }
        CommandBody::Processes { sort, limit } => {
            let v = super::procs::top(&sort, limit as usize, Duration::from_millis(500)).await.map_err(OpError::rejected)?;
            Ok(json!({"sort": sort, "processes": v}))
        }
        CommandBody::SecretSet { id, name, value_b64 } => {
            need_id(&id)?;
            if !crate::launch::valid_secret_name(&name) {
                return Err(OpError::rejected(format!("invalid secret name {name:?}")));
            }
            let value = base64::engine::general_purpose::STANDARD.decode(value_b64.trim()).map_err(|_| OpError::rejected("value_b64 is not base64"))?;
            if value.contains(&0) {
                return Err(OpError::rejected("secret values cannot contain NUL bytes"));
            }
            mkdir_private(&core.cfg.state_dir.join("secrets"))?;
            let dir = core.cfg.secret_dir(&id);
            mkdir_private(&dir)?;
            write_atomic(&dir.join(&name), &value, 0o600)?;
            log!(INFO, "secret", "{id}: wrote {name} ({} bytes)", value.len());
            let hint = match core.runtime_of(&id) {
                Some(RuntimeKind::Docker) => "re-apply the service to recreate its container with the new value",
                _ => "restart the service to load the new value",
            };
            Ok(json!({"id": id, "name": name, "written": true, "hint": hint}))
        }
        CommandBody::SecretCheck { id } => {
            need_id(&id)?;
            Ok(secret_check(core, &id))
        }
        CommandBody::RotateLogs { id } => {
            #[cfg(target_os = "macos")]
            {
                let r = super::rt_launchd::rotate(core, id.as_deref(), true).await;
                Ok(json!({"rotated": r}))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = id;
                Ok(json!({"rotated": [], "note": "docker's local log driver rotates container logs"}))
            }
        }
    }
}

/// Names only: which declared secrets have a (non-empty) value, which are missing, which
/// files exist that the declaration does not use.
pub fn secret_check(core: &Core, id: &str) -> Value {
    let declared: Vec<String> = core.spec_of(id).map(|s| s.exec.secrets).unwrap_or_default();
    let dir = core.cfg.secret_dir(id);
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str().map(str::to_string)).filter(|n| crate::launch::valid_secret_name(n)).collect())
        .unwrap_or_default();
    files.sort();
    let has_value = |n: &str| std::fs::metadata(dir.join(n)).is_ok_and(|m| m.is_file() && m.len() > 0);
    let present: Vec<&String> = declared.iter().filter(|n| has_value(n)).collect();
    let missing: Vec<&String> = declared.iter().filter(|n| !has_value(n)).collect();
    let extra: Vec<&String> = files.iter().filter(|n| !declared.contains(n)).collect();
    json!({"id": id, "managed": core.spec_of(id).is_some(), "declared": declared, "present": present, "missing": missing, "extra": extra, "ok": missing.is_empty()})
}

async fn post_result(hub: &HubClient, res: &CommandResult) {
    let mut b = Backoff::new(Duration::from_secs(30));
    for attempt in 1..=8 {
        match hub.post::<_, Value>("/v1/controller/results", res, Duration::from_secs(15)).await {
            Ok(_) => return,
            Err(e) => {
                log!(WARN, "command", "{}: posting result (attempt {attempt}): {e}", res.id);
                tokio::time::sleep(b.next_delay()).await;
            }
        }
    }
    log!(WARN, "command", "{}: result dropped after 8 attempts", res.id);
}

pub async fn poll_loop(core: Rc<Core>, hub: HubClient) {
    let cursor_path = core.cfg.state_dir.join("commands.cursor");
    let mut cursor: i64 = std::fs::read_to_string(&cursor_path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let mut backoff = Backoff::new(Duration::from_secs(60));
    log!(INFO, "command", "polling for commands after {cursor}");
    loop {
        let path = format!("/v1/controller/commands?after={cursor}&wait=25");
        match hub.get::<Vec<Command>>(&path, Duration::from_secs(40)).await {
            Ok(cmds) => {
                backoff.reset();
                for cmd in cmds {
                    if cmd.id <= cursor {
                        continue;
                    }
                    cursor = cmd.id;
                    if let Err(e) = write_atomic(&cursor_path, cursor.to_string().as_bytes(), 0o600) {
                        log!(WARN, "command", "saving cursor: {e}");
                    }
                    let core = core.clone();
                    let hub = hub.clone();
                    tokio::task::spawn_local(async move {
                        let res = execute(&core, cmd).await;
                        post_result(&hub, &res).await;
                    });
                }
            }
            Err(e) => {
                let d = match &e {
                    HubError::Status(401 | 403, _) => Duration::from_secs(60),
                    _ => backoff.next_delay(),
                };
                log!(WARN, "command", "poll: {e}; retrying in {} s", d.as_secs());
                tokio::time::sleep(d).await;
            }
        }
    }
}
