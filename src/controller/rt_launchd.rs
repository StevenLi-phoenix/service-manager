//! launchd runtime (macOS, architecture §5.2): one LaunchAgent per service running
//! `service-manager launch <id>`; lifecycle via launchctl; observation via kqueue on the
//! launch pid plus a 60 s `launchctl list` reconcile.

use std::rc::Rc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::core::{Core, Exit, Expect};
use super::jobs;
use super::fsutil::{mkdir, mkdir_private, write_atomic, write_if_changed};
use super::ops::{OpError, OpResult, run_pre, wait_gone};
use crate::launch::LaunchSpec;
use crate::log;
use crate::model::event::Severity;
use crate::model::spec::{Desired, RuntimeKind, ServiceSpec};
use crate::procutil::ident;
use crate::runtime::launchd::{ExitStatus, PrintInfo, ServicePlist, service_plist};
use crate::util::{INFO, WARN};

const C: &str = "launchd";

pub fn launch_spec(spec: &ServiceSpec) -> LaunchSpec {
    LaunchSpec {
        version: 1,
        argv: spec.exec.argv.clone(),
        workdir: spec.exec.workdir.clone(),
        env: spec.exec.env.clone(),
        secrets: spec.exec.secrets.clone(),
        stop_timeout_s: Some(spec.launchd.stop_timeout_s),
        job: spec.schedule.is_some(),
    }
}

pub fn plist_for(core: &Core, spec: &ServiceSpec) -> String {
    let label = core.cfg.label(&spec.id);
    let logs = core.cfg.service_logs(&spec.id);
    let (out, err) = (logs.join("stdout.log"), logs.join("stderr.log"));
    service_plist(&ServicePlist {
        label: &label,
        bin: &core.cfg.bin,
        id: &spec.id,
        restart: spec.launchd.restart,
        throttle_s: spec.launchd.throttle_s,
        stop_timeout_s: spec.launchd.stop_timeout_s,
        process_type: &spec.launchd.process_type,
        stdout: &out,
        stderr: &err,
        state_dir: core.cfg.state_dir_env.then_some(core.cfg.state_dir.as_path()),
        schedule: spec.schedule.as_ref(),
    })
}

fn launchd_ids(core: &Core) -> Vec<String> {
    core.svcs.borrow().values().filter(|s| s.spec.runtime == RuntimeKind::Launchd).map(|s| s.spec.id.clone()).collect()
}

fn idle(core: &Core, id: &str) -> &'static str {
    if jobs::is_job(core, id) { "scheduled" } else { "exited" }
}

fn start_ms(pid: i32) -> (u64, Option<i64>) {
    match ident(pid) {
        Some(i) => (i.start, Some((i.start / 1000) as i64)),
        None => (0, None),
    }
}

fn exit_from_print(i: &PrintInfo, reason: &str) -> Exit {
    let signal = i.last_signal.as_deref().and_then(|s| s.rsplit(':').next()?.trim().parse::<i32>().ok());
    Exit { code: if signal.is_some() { None } else { i.last_exit_code }, signal, reason: reason.into(), detail: i.last_signal.clone() }
}

/// Starts watching `pid`. False when it is already gone.
fn watch(core: &Core, id: &str, pid: i32) -> bool {
    match core.watcher.watch(pid) {
        Ok(()) => true,
        Err(e) => {
            log!(WARN, "launchd", "{id}: kqueue watch pid {pid}: {e}");
            false
        }
    }
}

/// Reads `launchctl print` and records a new pid if there is one.
pub async fn refresh(core: &Rc<Core>, id: &str) -> Option<PrintInfo> {
    let label = core.cfg.label(id);
    let info = match core.lc.print(&label).await {
        Ok(i) => i,
        Err(e) => {
            log!(WARN, "launchd", "{id}: {e}");
            return None;
        }
    };
    let obs = core.obs_of(id)?;
    match &info {
        None => {
            if obs.pid.is_none() {
                core.set_state(id, "not-loaded");
            }
        }
        Some(i) => match i.pid {
            Some(pid) if obs.pid != Some(pid) => {
                if watch(core, id, pid) {
                    let (st, ms) = start_ms(pid);
                    core.record_start(id, pid, st, ms, i.runs, C);
                }
            }
            Some(_) => {
                core.with_obs(id, |o| o.runs = i.runs.or(o.runs));
            }
            None => {
                if obs.pid.is_none() && obs.state != "crash-looping" {
                    core.set_state(id, idle(core, id));
                }
            }
        },
    }
    info
}

async fn wait_started(core: &Rc<Core>, id: &str, not: Option<i32>, timeout: Duration) -> Option<i32> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        refresh(core, id).await;
        if let Some(p) = core.obs_of(id).and_then(|o| o.pid) {
            if Some(p) != not {
                return Some(p);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// First observation after the controller starts: adopt running pids silently, and report what
/// changed while the controller was down (compared with `observed.json`).
pub async fn startup(core: &Rc<Core>) {
    for id in launchd_ids(core) {
        let Some(prev) = core.obs_of(&id) else { continue };
        let info = match core.lc.print(&core.cfg.label(&id)).await {
            Ok(i) => i,
            Err(e) => {
                log!(WARN, "launchd", "{id}: {e}");
                continue;
            }
        };
        let never_seen = prev.state.is_empty();
        let cur = info.as_ref().and_then(|i| i.pid);
        let (start, ms) = cur.map(start_ms).unwrap_or((0, None));
        let same = cur.is_some() && prev.pid == cur && prev.pid_start == start;
        if let (Some(old), false) = (prev.pid, same) {
            if !never_seen {
                let exit = match &info {
                    Some(i) => exit_from_print(i, "exited while the controller was down"),
                    None => Exit { reason: "not-loaded".into(), ..Default::default() },
                };
                log!(INFO, "launchd", "{id}: pid {old} gone while the controller was down");
                core.record_exit(&id, exit.clone(), C, None);
                jobs::finish(core, &id, Some((old, &exit)));
            }
        }
        match (cur, info.as_ref()) {
            (Some(pid), Some(i)) => {
                if !watch(core, &id, pid) {
                    continue;
                }
                if same || never_seen {
                    core.with_obs(&id, |o| {
                        o.pid = Some(pid);
                        o.pid_start = start;
                        o.started_at_ms = ms;
                        o.runs = i.runs;
                        o.state = "running".into();
                    });
                    core.save_obs(&id);
                    core.sources.borrow_mut().service_started(&id);
                } else {
                    core.record_start(&id, pid, start, ms, i.runs, C);
                }
            }
            (None, Some(i)) => {
                core.with_obs(&id, |o| {
                    o.runs = i.runs;
                    if o.last_exit.is_none() {
                        o.last_exit = i.last_exit_code.map(|c| format!("exit {c}"));
                    }
                });
                core.set_state(&id, idle(core, &id));
            }
            _ => core.set_state(&id, "not-loaded"),
        }
        log!(INFO, "launchd", "{id}: observed {}", core.obs_of(&id).map(|o| o.state).unwrap_or_default());
    }
}

/// A watched launch pid exited (kqueue).
pub fn on_exit(core: &Rc<Core>, st: ExitStatus) {
    let id = core.svcs.borrow().values().find(|s| s.spec.runtime == RuntimeKind::Launchd && s.obs.pid == Some(st.pid)).map(|s| s.spec.id.clone());
    let Some(id) = id else {
        log!(crate::util::DEBUG, "launchd", "exit of untracked pid {}", st.pid);
        return;
    };
    let exit = Exit {
        code: st.code.map(|c| c as i64),
        signal: st.signal,
        reason: if st.signal.is_some() { "signaled".into() } else { "exited".into() },
        detail: None,
    };
    let expected = core.obs_of(&id).map(|o| o.expect != Expect::Nothing).unwrap_or(false);
    let tail = if expected { None } else { super::logs::tail_bytes(&core.cfg.service_logs(&id).join("stderr.log"), 4096) };
    log!(INFO, "launchd", "{id}: pid {} {}", st.pid, exit.describe());
    core.record_exit(&id, exit.clone(), C, tail);
    if expected {
        jobs::skip(core, &id);
    } else {
        jobs::finish(core, &id, Some((st.pid, &exit)));
    }
    // KeepAlive relaunches within ~20 ms, or after ThrottleInterval for short-lived runs.
    let core = core.clone();
    tokio::task::spawn_local(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        refresh(&core, &id).await;
        if core.obs_of(&id).is_some_and(|o| o.pid.is_none()) {
            let throttle = core.spec_of(&id).map(|s| s.launchd.throttle_s).unwrap_or(10) as u64;
            tokio::time::sleep(Duration::from_secs(throttle + 1)).await;
            refresh(&core, &id).await;
        }
        if core.obs_of(&id).is_some_and(|o| o.pid.is_none()) {
            reap_orphans(&core, &id);
        }
    });
}

#[derive(Deserialize)]
struct RunRecord {
    launch_pid: i32,
    launch_start: u64,
    child_start: u64,
}

/// After a final exit (no relaunch coming), kill what the last run left in its process
/// group: a child that ignored SIGTERM survives a SIGKILLed `launch` (phase0-launchd.md).
pub fn reap_orphans(core: &Core, id: &str) {
    let Ok(raw) = std::fs::read(core.cfg.service_dir(id).join("run.json")) else { return };
    let Ok(r) = serde_json::from_slice::<RunRecord>(&raw) else { return };
    if ident(r.launch_pid).is_some_and(|p| p.start == r.launch_start) {
        return; // that launch is still alive and manages its own group
    }
    let stale: Vec<i32> = crate::procutil::pgrp_members(r.launch_pid)
        .into_iter()
        .filter(|p| ident(*p).is_some_and(|i| i.start >= r.child_start))
        .collect();
    if stale.is_empty() {
        return;
    }
    for p in &stale {
        unsafe { libc::kill(*p, libc::SIGKILL) };
    }
    log!(WARN, "launchd", "{id}: killed {} leftover processes of the previous run: {stale:?}", stale.len());
    core.svc_event("service.orphan_killed", Severity::Warning, id, C, json!({"pids": stale, "launch_pid": r.launch_pid}));
}

/// 60 s safety net: `launchctl list` once, compare with what kqueue told us.
pub async fn reconcile(core: &Rc<Core>) {
    let ids = launchd_ids(core);
    if ids.is_empty() {
        return;
    }
    let list = match core.lc.list().await {
        Ok(l) => l,
        Err(e) => {
            log!(WARN, "launchd", "reconcile: {e}");
            return;
        }
    };
    for id in ids {
        let Some(obs) = core.obs_of(&id) else { continue };
        let entry = list.get(&core.cfg.label(&id));
        let old_gone = obs.pid.is_some_and(|p| ident(p).is_none_or(|i| i.start != obs.pid_start));
        let missed = |status: Option<i64>| match status {
            Some(s) if s < 0 => Exit { signal: Some((-s) as i32), reason: "signaled".into(), ..Default::default() },
            Some(s) => Exit { code: Some(s), reason: "exited".into(), ..Default::default() },
            None => Exit { reason: "unknown".into(), ..Default::default() },
        };
        match entry {
            Some(e) => {
                if obs.missing {
                    log!(INFO, "launchd", "{id}: loaded again");
                    core.with_obs(&id, |o| o.missing = false);
                    core.save_obs(&id);
                }
                if old_gone && e.pid != obs.pid {
                    log!(WARN, "launchd", "{id}: reconcile found a missed exit of pid {:?}", obs.pid);
                    let exit = missed(e.status);
                    core.record_exit(&id, exit.clone(), C, None);
                    jobs::finish(core, &id, obs.pid.map(|p| (p, &exit)));
                }
                if e.pid.is_some() && e.pid != core.obs_of(&id).and_then(|o| o.pid) {
                    refresh(core, &id).await;
                } else if e.pid.is_none() && core.obs_of(&id).is_some_and(|o| o.pid.is_none() && o.state == "not-loaded") {
                    core.set_state(&id, idle(core, &id));
                }
                // Runs that started and ended between two reconciles.
                if core.obs_of(&id).is_some_and(|o| o.expect == Expect::Nothing) {
                    jobs::finish(core, &id, None);
                }
            }
            None => {
                if old_gone {
                    core.record_exit(&id, Exit { reason: "not-loaded".into(), ..Default::default() }, C, None);
                }
                if core.obs_of(&id).is_some_and(|o| o.pid.is_none()) {
                    core.set_state(&id, "not-loaded");
                }
                report_not_loaded(core, &id).await;
            }
        }
    }
    jobs::check_overdue(core);
}

/// A service that should run is not in launchd: a reload that failed half-way, a `bootout` by hand, a
/// login item switched off. launchd will never start it, and with no process there is no exit to
/// report either. Once per outage.
async fn report_not_loaded(core: &Core, id: &str) {
    let wanted = core.spec_of(id).is_some_and(|s| s.desired == Desired::Running) && core.obs_of(id).is_some_and(|o| !o.missing);
    // An operation in progress unloads and loads on its own; the list may also be older than its end.
    let lock = core.lock(id);
    let Ok(_g) = lock.try_lock() else { return };
    if !wanted || !matches!(core.lc.print(&core.cfg.label(id)).await, Ok(None)) {
        return;
    }
    core.with_obs(id, |o| o.missing = true);
    core.svc_event("service.not_loaded", Severity::Error, id, C, json!({"desired": "running", "hint": "launchd does not have this service; start it or apply its declaration again"}));
    core.save_obs(id);
}

/// Copytruncate rotation of every launchd service's logs (or one), off the main thread.
pub async fn rotate(core: &Rc<Core>, only: Option<&str>, force: bool) -> Vec<Value> {
    let jobs: Vec<(String, std::path::PathBuf, u32, u64)> = core
        .svcs
        .borrow()
        .values()
        .filter(|s| s.spec.runtime == RuntimeKind::Launchd && only.is_none_or(|o| o == s.spec.id))
        .map(|s| (s.spec.id.clone(), core.cfg.service_logs(&s.spec.id), s.spec.logs.keep, s.spec.logs.max_bytes))
        .collect();
    if jobs.is_empty() {
        return vec![];
    }
    let res = tokio::task::spawn_blocking(move || {
        jobs.into_iter()
            .flat_map(|(id, dir, keep, max)| super::logs::rotate_service(&dir, keep, max, force).into_iter().map(move |(f, n)| (id.clone(), f, n)))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    res.into_iter()
        .map(|(id, f, n)| {
            log!(INFO, "logs", "{id}: rotated {f} ({n} bytes)");
            json!({"id": id, "file": f, "bytes": n})
        })
        .collect()
}

// ------------------------------------------------------------ operations

pub async fn apply(core: &Rc<Core>, spec: &ServiceSpec) -> OpResult {
    let id = &spec.id;
    let cfg = &core.cfg;
    // Files: launch.json and the secret directory (0700/0600), log dir, plist.
    mkdir_private(&cfg.state_dir)?;
    mkdir_private(&cfg.state_dir.join("services"))?;
    mkdir_private(&cfg.service_dir(id))?;
    mkdir_private(&cfg.state_dir.join("secrets"))?;
    mkdir_private(&cfg.secret_dir(id))?;
    mkdir(&cfg.service_logs(id))?;
    mkdir(&cfg.launch_agents_dir)?;
    let ls = launch_spec(spec);
    crate::launch::validate(&ls).map_err(|e| OpError::rejected(e.msg))?;
    let launch_path = cfg.service_dir(id).join("launch.json");
    let plist_path = cfg.plist_path(id);
    // Previous contents, put back if converging fails: otherwise the next apply finds the new
    // files already in place, reports "unchanged" and never loads them.
    let old_launch = std::fs::read(&launch_path).ok();
    let old_plist = std::fs::read(&plist_path).ok();
    let launch_changed = write_if_changed(&launch_path, &serde_json::to_vec_pretty(&ls).map_err(|e| e.to_string())?, 0o600)?;
    let plist_changed = write_if_changed(&plist_path, plist_for(core, spec).as_bytes(), 0o644)?;
    let missing: Vec<&String> = spec
        .exec
        .secrets
        .iter()
        .filter(|n| std::fs::metadata(cfg.secret_dir(id).join(n)).map(|m| m.len() == 0).unwrap_or(true))
        .collect();
    log!(INFO, "launchd", "{id}: apply (plist {}, launch.json {})", if plist_changed { "changed" } else { "same" }, if launch_changed { "changed" } else { "same" });

    let label = cfg.label(id);
    let info = core.lc.print(&label).await?;
    let pid = info.as_ref().and_then(|i| i.pid);
    let job = spec.schedule.is_some();
    let was_job = old_launch.as_deref().and_then(|b| serde_json::from_slice::<LaunchSpec>(b).ok()).is_some_and(|l| l.job);
    if was_job && !job {
        jobs::disarm(core, id);
        core.with_obs(id, |o| o.job = None);
    }
    if job && spec.desired == Desired::Running && (info.is_none() || !was_job) {
        jobs::arm(core, id);
    }
    let converged: Result<&str, OpError> = async { Ok(match spec.desired {
        Desired::Running => {
            if info.is_none() {
                core.lc.enable(&label).await?;
                core.lc.bootstrap(&label, &plist_path).await?;
                if job {
                    refresh(core, id).await;
                    "scheduled"
                } else {
                    wait_started(core, id, None, Duration::from_secs(5)).await;
                    "bootstrapped"
                }
            } else if plist_changed {
                if let (Some(p), true) = (pid, was_job) {
                    return Err(OpError::rejected(format!("{id}: a run is in progress (pid {p}); apply again when it has ended, or stop the job first")));
                }
                if pid.is_some() {
                    run_pre(spec).await?;
                    core.with_obs(id, |o| o.expect = Expect::Restart);
                }
                core.lc.bootout(&label).await?;
                if let Some(p) = pid {
                    let st = ident(p).map(|i| i.start);
                    if !wait_gone(p, st, Duration::from_secs(spec.launchd.stop_timeout_s as u64 + 5)).await {
                        return Err(OpError::error(format!("{id}: pid {p} still running after bootout")));
                    }
                }
                wait_until_launchd_forgets(core, &label).await;
                core.lc.enable(&label).await?;
                core.lc.bootstrap(&label, &plist_path).await?;
                if job {
                    core.with_obs(id, |o| o.expect = Expect::Nothing);
                    refresh(core, id).await;
                    "rescheduled"
                } else {
                    wait_started(core, id, pid, Duration::from_secs(5)).await;
                    "reloaded"
                }
            } else if job {
                // `launch` reads launch.json at every run, so a changed argv/env needs no restart.
                if launch_changed { "updated for the next run" } else { "unchanged" }
            } else if launch_changed && pid.is_some() {
                run_pre(spec).await?;
                restart(core, id).await?;
                "restarted"
            } else if pid.is_none() {
                core.lc.enable(&label).await?;
                core.lc.kickstart(&label).await?;
                wait_started(core, id, None, Duration::from_secs(5)).await;
                "started"
            } else {
                "unchanged"
            }
        }
        Desired::Stopped => {
            if info.is_some() {
                run_pre(spec).await?;
                stop(core, id).await?;
                "stopped"
            } else {
                core.lc.disable(&label).await?;
                core.set_state(id, "not-loaded");
                "unchanged"
            }
        }
    }) }
    .await;
    let action = match converged {
        Ok(a) => a,
        Err(e) => {
            if launch_changed {
                restore(&launch_path, old_launch.as_deref(), 0o600);
            }
            if plist_changed {
                restore(&plist_path, old_plist.as_deref(), 0o644);
            }
            log!(WARN, "launchd", "{id}: apply failed, previous plist/launch.json restored so the next apply retries");
            if info.is_some() && old_plist.is_some() && matches!(core.lc.print(&label).await, Ok(None)) {
                return Err(reload_previous(core, id, &plist_path, e).await);
            }
            return Err(e);
        }
    };
    let obs = core.obs_of(id).unwrap_or_default();
    Ok(json!({
        "action": action,
        "label": label,
        "plist": plist_path.display().to_string(),
        "plist_changed": plist_changed,
        "launch_json_changed": launch_changed,
        "missing_secrets": missing,
        "pid": obs.pid,
        "state": obs.state,
    }))
}

/// The old job was booted out but the new one could not be loaded: load the previous version (its
/// files are back in place) rather than leave the service down. Returns `e` with what came of it.
async fn reload_previous(core: &Rc<Core>, id: &str, plist: &std::path::Path, e: OpError) -> OpError {
    let label = core.cfg.label(id);
    let outcome = match core.lc.bootstrap(&label, plist).await {
        Ok(()) => {
            if !jobs::is_job(core, id) {
                wait_started(core, id, None, Duration::from_secs(5)).await;
            }
            "the previous version is loaded again".to_string()
        }
        Err(e2) => format!("the service is down: loading the previous version failed too ({e2})"),
    };
    // The exit this apply asked for is over; the next one is not requested.
    core.with_obs(id, |o| o.expect = Expect::Nothing);
    log!(WARN, "launchd", "{id}: {outcome}");
    OpError { status: e.status, msg: format!("{}; {outcome}", e.msg) }
}

/// Puts back a file's previous contents (or removes it if it did not exist).
fn restore(path: &std::path::Path, old: Option<&[u8]>, mode: u32) {
    let r = match old {
        Some(b) => write_atomic(path, b, mode),
        None => std::fs::remove_file(path),
    };
    if let Err(e) = r {
        log!(WARN, "launchd", "restore {}: {e}", path.display());
    }
}

/// bootout returns before launchd has removed the job; bootstrap of the same label fails
/// until it has.
async fn wait_until_launchd_forgets(core: &Core, label: &str) {
    for _ in 0..50 {
        if matches!(core.lc.print(label).await, Ok(None)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// For a scheduled job this is "run now" (enabling the schedule first if it was stopped).
pub async fn start(core: &Rc<Core>, id: &str) -> OpResult {
    let label = core.cfg.label(id);
    let info = core.lc.print(&label).await?;
    if let Some(p) = info.as_ref().and_then(|i| i.pid) {
        refresh(core, id).await;
        return Ok(json!({"action": "already running", "pid": p}));
    }
    core.lc.enable(&label).await?;
    if info.is_none() {
        let plist = core.cfg.plist_path(id);
        if !plist.exists() {
            return Err(OpError::error(format!("{} is missing; apply the service again", plist.display())));
        }
        core.lc.bootstrap(&label, &plist).await?;
    }
    if jobs::is_job(core, id) {
        if info.is_none() {
            jobs::arm(core, id);
        }
        return run_now(core, id, info.and_then(|i| i.runs).unwrap_or(0)).await;
    }
    if info.is_some() {
        core.lc.kickstart(&label).await?;
    }
    match wait_started(core, id, None, Duration::from_secs(5)).await {
        Some(p) => Ok(json!({"action": "started", "pid": p})),
        None => Err(OpError::error(format!("{id}: no process 5 s after start (see its stderr.log)"))),
    }
}

/// Kickstarts a job and waits until the run is visible; a short one may already be over, which only
/// launchd's run count shows.
async fn run_now(core: &Rc<Core>, id: &str, runs_before: i64) -> OpResult {
    core.lc.kickstart(&core.cfg.label(id)).await?;
    for _ in 0..20 {
        let info = refresh(core, id).await;
        if let Some(p) = core.obs_of(id).and_then(|o| o.pid) {
            return Ok(json!({"action": "run started", "pid": p}));
        }
        // With a pid it is still going: right after the kickstart that is launchd's own xpcproxy,
        // which kqueue may not watch yet.
        if info.is_some_and(|i| i.pid.is_none() && i.runs.unwrap_or(0) > runs_before) {
            jobs::finish(core, id, None);
            return Ok(json!({"action": "run finished", "last_exit": core.obs_of(id).and_then(|o| o.last_exit)}));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(OpError::error(format!("{id}: launchd did not start the run within 5 s")))
}

/// disable (persists across reboots) + bootout, then wait for the exit.
pub async fn stop(core: &Rc<Core>, id: &str) -> OpResult {
    let label = core.cfg.label(id);
    let timeout = core.spec_of(id).map(|s| s.launchd.stop_timeout_s).unwrap_or(20) as u64 + 5;
    let info = core.lc.print(&label).await?;
    let pid = info.as_ref().and_then(|i| i.pid).or(core.obs_of(id).and_then(|o| o.pid));
    if pid.is_some() {
        core.with_obs(id, |o| o.expect = Expect::Stop);
    }
    if let Err(e) = core.lc.disable(&label).await {
        log!(WARN, "launchd", "{id}: {e}");
    }
    if info.is_some() {
        core.lc.bootout(&label).await?;
    }
    if let Some(p) = pid {
        let st = ident(p).map(|i| i.start);
        if !wait_gone(p, st, Duration::from_secs(timeout)).await {
            return Err(OpError::error(format!("{id}: pid {p} still running {timeout} s after bootout")));
        }
        // Let the kqueue handler record the exit; record it here if it was never watched.
        for _ in 0..20 {
            if core.obs_of(id).is_none_or(|o| o.pid != Some(p)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if core.obs_of(id).is_some_and(|o| o.pid == Some(p)) {
            core.record_exit(id, Exit { reason: "stopped".into(), ..Default::default() }, C, None);
        }
    } else {
        core.with_obs(id, |o| o.expect = Expect::Nothing);
    }
    reap_orphans(core, id);
    jobs::disarm(core, id);
    core.set_state(id, "not-loaded");
    Ok(json!({"action": "stopped", "pid": pid}))
}

/// `launchctl kill SIGTERM` and let KeepAlive relaunch; kickstart if it does not (on-failure /
/// never policies), bootstrap if the job is not loaded.
pub async fn restart(core: &Rc<Core>, id: &str) -> OpResult {
    let label = core.cfg.label(id);
    let spec = core.spec_of(id).ok_or_else(|| OpError::error("gone"))?;
    let info = core.lc.print(&label).await?;
    let Some(old) = info.as_ref().and_then(|i| i.pid) else {
        return start(core, id).await.map(|mut v| {
            v["action"] = json!("started (was not running)");
            v
        });
    };
    refresh(core, id).await;
    let st = ident(old).map(|i| i.start);
    core.with_obs(id, |o| o.expect = Expect::Restart);
    core.lc.kill("SIGTERM", &label).await?;
    let timeout = Duration::from_secs(spec.launchd.stop_timeout_s as u64 + 5);
    if !wait_gone(old, st, timeout).await {
        return Err(OpError::error(format!("{id}: pid {old} still running {} s after SIGTERM", timeout.as_secs())));
    }
    let mut new = wait_started(core, id, Some(old), Duration::from_secs(spec.launchd.throttle_s as u64 + 3)).await;
    if new.is_none() {
        core.lc.kickstart(&label).await?;
        new = wait_started(core, id, Some(old), Duration::from_secs(5)).await;
    }
    match new {
        Some(p) => Ok(json!({"action": "restarted", "old_pid": old, "pid": p})),
        None => {
            core.with_obs(id, |o| o.expect = Expect::Nothing);
            Err(OpError::error(format!("{id}: no new process after restart (see its stderr.log)")))
        }
    }
}

/// bootout, delete the plist and launch.json; logs and secrets stay.
pub async fn remove(core: &Rc<Core>, id: &str) -> OpResult {
    let label = core.cfg.label(id);
    let info = core.lc.print(&label).await?;
    if info.is_some() {
        stop(core, id).await?;
        wait_until_launchd_forgets(core, &label).await;
    }
    // Clear the disabled override so a later re-apply starts cleanly.
    if let Err(e) = core.lc.enable(&label).await {
        log!(WARN, "launchd", "{id}: {e}");
    }
    let plist = core.cfg.plist_path(id);
    if let Err(e) = std::fs::remove_file(&plist) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(OpError::error(format!("{}: {e}", plist.display())));
        }
    }
    Ok(json!({"action": "removed", "plist": plist.display().to_string()}))
}
