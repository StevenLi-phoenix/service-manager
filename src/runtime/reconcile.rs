//! Docker state reconciler: keeps the last known inspect state of each labeled container
//! and turns differences into service events. Live stream events and the periodic / on-reconnect
//! reconcile both feed `observe`, so a transition is reported once whichever path sees it first.

use super::docker::{Inspect, LABEL};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CState {
    pub name: String,
    pub service: String,
    pub status: String,
    pub running: bool,
    pub started_at: String,
    pub finished_at: String,
    pub exit_code: i64,
    pub oom_killed: bool,
    pub health: String,
    pub restart_count: i64,
    pub pid: i64,
}

impl From<&Inspect> for CState {
    fn from(i: &Inspect) -> Self {
        CState {
            name: i.name.trim_start_matches('/').to_string(),
            service: i.config.labels.get(LABEL).cloned().unwrap_or_default(),
            status: i.state.status.clone(),
            running: i.state.running,
            started_at: i.state.started_at.clone(),
            finished_at: i.state.finished_at.clone(),
            exit_code: i.state.exit_code,
            oom_killed: i.state.oom_killed,
            health: i.state.health.as_ref().map(|h| h.status.clone()).unwrap_or_default(),
            restart_count: i.restart_count,
            pid: i.state.pid,
        }
    }
}

fn set(t: &str) -> bool {
    !t.is_empty() && t != ZERO_TIME
}

#[derive(Default)]
pub struct Reconciler {
    pub known: HashMap<String, CState>,
    /// (container id, kind, instance key) of every transition already reported.
    emitted: HashSet<(String, String, String)>,
    pub suppressed_duplicates: u64,
}

impl Reconciler {
    /// Diffs a fresh inspect against the last known state; returns new events (kind + fields).
    pub fn observe(&mut self, id: &str, new: CState) -> Vec<Value> {
        let prev = self.known.get(id).cloned();
        let mut out = vec![];
        let mut push = |me: &mut Self, kind: &str, key: String, extra: Value| {
            if !me.emitted.insert((id.to_string(), kind.to_string(), key)) {
                me.suppressed_duplicates += 1;
                return;
            }
            let mut v = json!({"kind": kind, "container": &id[..id.len().min(12)], "name": new.name, "service": new.service});
            if let (Value::Object(m), Value::Object(e)) = (&mut v, extra) {
                m.extend(e);
            }
            out.push(v);
        };
        match &prev {
            None => push(
                self,
                "service.discovered",
                new.started_at.clone(),
                json!({"status": new.status, "restart_count": new.restart_count, "health": new.health}),
            ),
            Some(p) => {
                if set(&new.finished_at) && new.finished_at != p.finished_at {
                    push(self, "service.exited", new.finished_at.clone(), json!({"code": new.exit_code, "finished_at": new.finished_at}));
                    if new.oom_killed {
                        push(self, "service.oom", new.finished_at.clone(), json!({"finished_at": new.finished_at}));
                    }
                }
                if new.restart_count > p.restart_count {
                    push(
                        self,
                        "service.restarted",
                        format!("{}", new.restart_count),
                        json!({"delta": new.restart_count - p.restart_count, "restart_count": new.restart_count}),
                    );
                }
                if set(&new.started_at) && new.started_at != p.started_at {
                    push(self, "service.started", new.started_at.clone(), json!({"started_at": new.started_at, "running": new.running}));
                }
                // Docker marks a stopped container's health "unhealthy"; that is the exit
                // (already reported above), not a health transition.
                if new.health != p.health && !new.health.is_empty() && new.running {
                    push(self, "health.changed", format!("{}|{}", new.started_at, new.health), json!({"from": p.health, "to": new.health}));
                }
            }
        }
        self.known.insert(id.to_string(), new);
        out
    }

    /// Containers no longer present after a full list.
    pub fn remove_missing(&mut self, present: &HashSet<String>) -> Vec<Value> {
        let gone: Vec<String> = self.known.keys().filter(|k| !present.contains(*k)).cloned().collect();
        self.emitted.retain(|(id, _, _)| !gone.contains(id));
        gone.into_iter()
            .filter_map(|id| {
                let s = self.known.remove(&id)?;
                Some(json!({"kind": "service.removed", "container": &id[..id.len().min(12)], "name": s.name, "service": s.service}))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(started: &str, finished: &str, rc: i64, code: i64) -> CState {
        CState { name: "c".into(), service: "p0".into(), status: "running".into(), running: true, started_at: started.into(), finished_at: finished.into(), exit_code: code, restart_count: rc, ..Default::default() }
    }

    #[test]
    fn diff_and_dedupe() {
        let mut r = Reconciler::default();
        assert_eq!(r.observe("id1", st("t1", ZERO_TIME, 0, 0))[0]["kind"], "service.discovered");
        // Same state again: nothing.
        assert!(r.observe("id1", st("t1", ZERO_TIME, 0, 0)).is_empty());
        // A gap with 4 restarts: one exit (last), one restart delta, one start.
        let ev = r.observe("id1", st("t5", "f4", 4, 3));
        let kinds: Vec<_> = ev.iter().map(|e| e["kind"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["service.exited", "service.restarted", "service.started"]);
        assert_eq!(ev[1]["delta"], 4);
        assert_eq!(ev[0]["code"], 3);
        assert!(r.observe("id1", st("t5", "f4", 4, 3)).is_empty());
        // A state regression then the same values again (e.g. stale inspect) is suppressed.
        r.known.insert("id1".into(), st("t4", "f3", 3, 3));
        assert!(r.observe("id1", st("t5", "f4", 4, 3)).is_empty());
        assert_eq!(r.suppressed_duplicates, 3);
        // Stopping a healthy container: an exit, no health transition.
        let mut healthy = st("t5", "f4", 4, 3);
        healthy.health = "healthy".into();
        r.known.insert("id1".into(), healthy.clone());
        let mut stopped = healthy.clone();
        stopped.running = false;
        stopped.health = "unhealthy".into();
        stopped.finished_at = "f5".into();
        let kinds: Vec<_> = r.observe("id1", stopped).iter().map(|e| e["kind"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["service.exited"]);
        let gone = r.remove_missing(&HashSet::new());
        assert_eq!(gone[0]["kind"], "service.removed");
        assert!(r.emitted.is_empty());
    }
}
