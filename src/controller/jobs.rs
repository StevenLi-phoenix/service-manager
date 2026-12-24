//! Scheduled jobs (`[schedule]` in a declaration): launchd starts the runs, the controller reports
//! how they ended. `launch` leaves each run's result in `last_run.json`, because a run shorter than
//! the 60 s reconcile is never seen alive. Events: `job.succeeded`, `job.failed`, `job.overdue`
//! (no success for `max_age_s`) and `job.disabled` (stopped or removed while failing).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::core::{Core, Exit};
use crate::launch::LastRun;
use crate::log;
use crate::model::event::{Severity, sanitize_untrusted};
use crate::model::spec::{Desired, ServiceSpec};
use crate::util::{INFO, WARN, now_ms, rfc3339};

const C: &str = "launchd";

/// What the controller remembers of a job's runs (in `observed.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobObs {
    /// When the schedule was enabled: the overdue clock starts here until the first success.
    pub since_ms: i64,
    /// Start of the last run already reported; older or equal records are not news.
    pub last_run_ms: Option<i64>,
    pub last_ok: Option<bool>,
    pub last_success_ms: Option<i64>,
    pub overdue: bool,
}

impl JobObs {
    /// The job's health is the result of its last run.
    pub fn health(&self) -> &'static str {
        match (self.overdue, self.last_ok) {
            (true, _) | (_, Some(false)) => "unhealthy",
            (_, Some(true)) => "healthy",
            _ => "unknown",
        }
    }

    fn failing(&self) -> bool {
        self.health() == "unhealthy"
    }

    /// Takes in a finished run. None if it was reported before.
    fn finished(&mut self, r: &LastRun) -> Option<bool> {
        if self.last_run_ms.is_some_and(|t| r.started_ms <= t) {
            return None;
        }
        let ok = r.code == Some(0) && r.signal.is_none() && r.error.is_none();
        self.last_run_ms = Some(r.started_ms);
        self.last_ok = Some(ok);
        if ok {
            self.last_success_ms = Some(r.ended_ms);
            self.overdue = false;
        }
        Some(ok)
    }

    /// True once when the job passes `max_age_s` without a success.
    fn becomes_overdue(&mut self, max_age_s: u32, now: i64) -> bool {
        let base = self.last_success_ms.unwrap_or(0).max(self.since_ms);
        if self.overdue || now - base <= max_age_s as i64 * 1000 {
            return false;
        }
        self.overdue = true;
        true
    }
}

pub fn is_job(core: &Core, id: &str) -> bool {
    core.svcs.borrow().get(id).is_some_and(|s| s.spec.schedule.is_some())
}

/// State of a loaded launchd job without a process.
pub fn idle_state(spec: &ServiceSpec) -> &'static str {
    if spec.schedule.is_some() { "scheduled" } else { "exited" }
}

fn read_last_run(core: &Core, id: &str) -> Option<LastRun> {
    let raw = std::fs::read(core.cfg.service_dir(id).join("last_run.json")).ok()?;
    match serde_json::from_slice(&raw) {
        Ok(r) => Some(r),
        Err(e) => {
            log!(WARN, "jobs", "{id}: last_run.json: {e}");
            None
        }
    }
}

/// The schedule is (re)enabled: restart the overdue clock and ignore runs from before.
pub fn arm(core: &Core, id: &str) {
    let seen = read_last_run(core, id).map(|r| r.started_ms);
    core.with_obs(id, |o| {
        let j = o.job.get_or_insert_default();
        j.since_ms = now_ms();
        j.last_run_ms = j.last_run_ms.max(seen);
    });
    core.save_obs(id);
}

/// The schedule is off (stopped, removed, or no longer a job): close an open failure.
pub fn disarm(core: &Core, id: &str) {
    let failing = core.with_obs(id, |o| {
        let Some(j) = &mut o.job else { return false };
        let f = j.failing();
        j.overdue = false;
        j.last_ok = None;
        f
    });
    if failing == Some(true) {
        core.svc_event("job.disabled", Severity::Info, id, C, json!({"reason": "schedule turned off while failing"}));
    }
    core.save_obs(id);
}

/// A run we ended on purpose (restart): not a failure.
pub fn skip(core: &Core, id: &str) {
    if let Some(r) = read_last_run(core, id) {
        core.with_obs(id, |o| {
            let j = o.job.get_or_insert_default();
            j.last_run_ms = j.last_run_ms.max(Some(r.started_ms));
        });
        core.save_obs(id);
    }
}

/// Reports a finished run that was not reported yet. `exited` is the launch pid and exit the
/// controller itself saw; without a matching record (`launch` was SIGKILLed) that is the result.
pub fn finish(core: &Core, id: &str, exited: Option<(i32, &Exit)>) {
    if !is_job(core, id) {
        return;
    }
    let run = match (read_last_run(core, id), exited) {
        (Some(r), None) => r,
        (Some(r), Some((pid, _))) if r.launch_pid == pid => r,
        (_, Some((pid, e))) => {
            let now = now_ms();
            LastRun {
                launch_pid: pid,
                started_ms: core.obs_of(id).and_then(|o| o.started_at_ms).unwrap_or(now),
                ended_ms: now,
                code: e.code.map(|c| c as i32),
                signal: e.signal,
                error: (e.code.is_none() && e.signal.is_none()).then(|| e.reason.clone()),
            }
        }
        (None, None) => return,
    };
    let Some(Some(ok)) = core.with_obs(id, |o| {
        let res = o.job.get_or_insert_default().finished(&run);
        if res.is_some() {
            o.last_exit = Some(match (run.signal, run.code) {
                (Some(s), _) => format!("signal {s}"),
                (None, Some(c)) => format!("exit {c}"),
                (None, None) => run.error.clone().unwrap_or_default(),
            });
        }
        res
    }) else {
        return;
    };
    let mut data = json!({
        "started_at": rfc3339(run.started_ms),
        "duration_s": (run.ended_ms - run.started_ms).max(0) as f64 / 1000.0,
        "exit_code": run.code,
        "signal": run.signal,
    });
    log!(INFO, "jobs", "{id}: run {} in {} s", if ok { "succeeded" } else { "failed" }, data["duration_s"]);
    if ok {
        core.svc_event("job.succeeded", Severity::Info, id, C, data);
    } else {
        if let Some(e) = &run.error {
            data["error"] = json!(sanitize_untrusted(e, 500));
        }
        if let Some(t) = super::logs::tail_bytes(&core.cfg.service_logs(id).join("stderr.log"), 4096) {
            data["untrusted"] = json!({"last_stderr": sanitize_untrusted(&t, 4096)});
        }
        core.svc_event("job.failed", Severity::Error, id, C, data);
    }
    core.save_obs(id);
}

/// Periodic: jobs whose last success is older than `max_age_s`.
pub fn check_overdue(core: &Core) {
    let now = now_ms();
    let mut late: Vec<(String, Value)> = vec![];
    for s in core.svcs.borrow_mut().values_mut() {
        let Some(max) = s.spec.schedule.as_ref().and_then(|c| c.max_age_s) else { continue };
        if s.spec.desired != Desired::Running {
            continue;
        }
        let Some(j) = &mut s.obs.job else { continue };
        if j.becomes_overdue(max, now) {
            late.push((s.spec.id.clone(), json!({"max_age_s": max, "last_success_at": j.last_success_ms.map(rfc3339), "enabled_at": rfc3339(j.since_ms), "running": s.obs.pid.is_some()})));
        }
    }
    for (id, data) in late {
        core.svc_event("job.overdue", Severity::Error, &id, C, data);
        core.save_obs(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(started_ms: i64, code: i32) -> LastRun {
        LastRun { launch_pid: 1, started_ms, ended_ms: started_ms + 500, code: Some(code), signal: None, error: None }
    }

    #[test]
    fn each_run_is_reported_once() {
        let mut j = JobObs { since_ms: 1000, ..Default::default() };
        assert_eq!(j.health(), "unknown");
        assert_eq!(j.finished(&run(2000, 0)), Some(true));
        assert_eq!(j.finished(&run(2000, 0)), None);
        assert_eq!((j.health(), j.last_success_ms), ("healthy", Some(2500)));
        assert_eq!(j.finished(&run(3000, 7)), Some(false));
        assert_eq!((j.health(), j.last_success_ms), ("unhealthy", Some(2500)));
        assert_eq!(j.finished(&LastRun { error: Some("missing secrets: X".into()), ..run(4000, 0) }), Some(false));
    }

    #[test]
    fn overdue_once_until_a_success() {
        let mut j = JobObs { since_ms: 1_000_000, ..Default::default() };
        assert!(!j.becomes_overdue(60, 1_060_000));
        assert!(j.becomes_overdue(60, 1_060_001), "never ran: counted from enabling");
        assert!(!j.becomes_overdue(60, 2_000_000), "reported once");
        assert_eq!(j.finished(&run(2_000_000, 1)), Some(false));
        assert!(j.overdue, "a failed run does not end it");
        assert_eq!(j.finished(&run(2_100_000, 0)), Some(true));
        assert!(!j.overdue && !j.becomes_overdue(60, 2_160_000));
        assert!(j.becomes_overdue(60, 2_160_501));
    }
}
