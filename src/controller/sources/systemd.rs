//! `systemd` source (architecture §8.1): `systemctl show` of the configured units every interval;
//! after a baseline, `systemd.unit_state` when ActiveState changes (error severity when it
//! becomes `failed`) and `systemd.unit_restarted` when NRestarts grows. Gauges
//! `systemd.active{unit}` and `systemd.n_restarts{unit}`.
//!
//! config: `{ "units": ["caddy.service"], "user"?: false, "timeout_s"?: 10 }`

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::core::{Ctx, Gauge, Tick};
use super::exec::run_cmd;
use crate::model::event::Severity;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemdConfig {
    pub units: Vec<String>,
    #[serde(default)]
    pub user: bool,
    #[serde(default = "d10")]
    pub timeout_s: u64,
}
fn d10() -> u64 {
    10
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unit {
    pub load: String,
    pub active: String,
    pub sub: String,
    pub result: String,
    pub n_restarts: Option<i64>,
    pub exec_main_status: Option<i64>,
}

pub fn valid_unit(u: &str) -> bool {
    !u.is_empty() && !u.starts_with('-') && u.len() <= 256 && u.chars().all(|c| c.is_ascii_alphanumeric() || ":_.@-\\".contains(c))
}

/// Parses `systemctl show -p ...` output (`Key=Value` lines).
pub fn parse_show(s: &str) -> Unit {
    let mut u = Unit::default();
    for line in s.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "LoadState" => u.load = v.into(),
            "ActiveState" => u.active = v.into(),
            "SubState" => u.sub = v.into(),
            "Result" => u.result = v.into(),
            "NRestarts" => u.n_restarts = v.trim().parse().ok(),
            "ExecMainStatus" => u.exec_main_status = v.trim().parse().ok(),
            _ => {}
        }
    }
    if u.load == "not-found" {
        u.active = "not-found".into();
    }
    u
}

pub struct Systemd {
    cfg: SystemdConfig,
    prev: BTreeMap<String, Unit>,
}

impl Systemd {
    pub fn new(cfg: SystemdConfig) -> Result<Systemd, String> {
        if let Some(bad) = cfg.units.iter().find(|u| !valid_unit(u)) {
            return Err(format!("systemd: invalid unit name {bad:?}"));
        }
        Ok(Systemd { cfg, prev: BTreeMap::new() })
    }

    pub fn observe(&mut self, ctx: &Ctx, name: &str, u: Unit) -> Vec<crate::model::event::Event> {
        let mut evs = vec![];
        let ev = |ty: &str, sev: Severity, data: serde_json::Value| {
            let mut e = ctx.event(ty, sev).data(data).correlation(&format!("systemd:{name}"));
            e.subject = Some(format!("unit/{name}"));
            e
        };
        if let Some(p) = self.prev.get(name) {
            if p.active != u.active {
                let sev = if u.active == "failed" { Severity::Error } else { Severity::Info };
                evs.push(ev("systemd.unit_state", sev, json!({
                    "unit": name, "from": p.active, "to": u.active, "sub_state": u.sub,
                    "result": u.result, "exit_status": u.exec_main_status,
                })));
            }
            if let (Some(a), Some(b)) = (p.n_restarts, u.n_restarts)
                && b > a
            {
                evs.push(ev("systemd.unit_restarted", Severity::Warning, json!({
                    "unit": name, "restarts": b - a, "n_restarts": b, "result": u.result, "exit_status": u.exec_main_status,
                })));
            }
        } else if u.active == "failed" {
            evs.push(ev("systemd.unit_state", Severity::Error, json!({ "unit": name, "from": null, "to": "failed", "result": u.result })));
        }
        self.prev.insert(name.to_string(), u);
        evs
    }
}

impl Tick for Systemd {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let mut errors = vec![];
        let mut gauges = vec![];
        for unit in self.cfg.units.clone() {
            let mut argv = vec!["systemctl".to_string()];
            if self.cfg.user {
                argv.push("--user".into());
            }
            for p in ["show", "-p", "LoadState", "-p", "ActiveState", "-p", "SubState", "-p", "NRestarts", "-p", "Result", "-p", "ExecMainStatus", "--"] {
                argv.push(p.into());
            }
            argv.push(unit.clone());
            match run_cmd(&argv, Duration::from_secs(self.cfg.timeout_s.max(1)), 64 * 1024).await {
                Ok(o) if o.ok() => {
                    let u = parse_show(&o.stdout_str());
                    gauges.push(Gauge::new("systemd.active", &[("unit", &unit)], (u.active == "active") as u8 as f64));
                    if let Some(n) = u.n_restarts {
                        gauges.push(Gauge::new("systemd.n_restarts", &[("unit", &unit)], n as f64));
                    }
                    for e in self.observe(ctx, &unit, u) {
                        ctx.send(e);
                    }
                }
                Ok(o) => errors.push(format!("{unit}: exit {:?}: {}", o.code, o.tail(200))),
                Err(e) => errors.push(format!("{unit}: {e}")),
            }
        }
        ctx.set_gauges(gauges);
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_show_and_validates_names() {
        let u = parse_show("LoadState=loaded\nActiveState=active\nSubState=running\nNRestarts=4\nResult=success\nExecMainStatus=0\n");
        assert_eq!(u, Unit { load: "loaded".into(), active: "active".into(), sub: "running".into(), result: "success".into(), n_restarts: Some(4), exec_main_status: Some(0) });
        assert_eq!(parse_show("LoadState=not-found\nActiveState=inactive\n").active, "not-found");
        assert!(valid_unit("caddy.service") && valid_unit("getty@tty1.service") && valid_unit("dev-disk-by\\x2dlabel.device"));
        assert!(!valid_unit("--all") && !valid_unit("a b") && !valid_unit(""));
    }

    #[test]
    fn events_on_changes_after_baseline() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("server".into(), tx, Default::default(), "sd", "systemd");
        let mut s = Systemd::new(SystemdConfig { units: vec!["x.service".into()], user: false, timeout_s: 10 }).unwrap();
        let u = |a: &str, n: i64| Unit { active: a.into(), n_restarts: Some(n), ..Default::default() };
        assert!(s.observe(&ctx, "x.service", u("active", 2)).is_empty());
        assert!(s.observe(&ctx, "x.service", u("active", 2)).is_empty());
        let e = s.observe(&ctx, "x.service", u("active", 3));
        assert_eq!((e[0].ty.as_str(), e[0].data["restarts"].as_i64()), ("systemd.unit_restarted", Some(1)));
        let e = s.observe(&ctx, "x.service", u("failed", 3));
        assert_eq!((e[0].ty.as_str(), e[0].severity), ("systemd.unit_state", Severity::Error));
        assert!(Systemd::new(SystemdConfig { units: vec!["-x".into()], user: false, timeout_s: 1 }).is_err());
    }
}
