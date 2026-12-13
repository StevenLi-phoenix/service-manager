//! `tailscale` source (architecture §8.1; plan.md §2 "Tailscale Services 广播"):
//! `tailscale status --json` for the backend and the configured peers' online state, and
//! `tailscale debug prefs` → `AdvertiseServices` for the Tailscale Services this node must
//! advertise (`ams.ops.actions.missing_services`). Events are edge-triggered after a baseline:
//! `tailscale.down` / `tailscale.up`, `tailscale.peer_offline` / `tailscale.peer_online`,
//! `node.tailscale_service_missing` (again whenever the missing set changes) /
//! `node.tailscale_service_restored`. AMS re-escalated a missing service every 30 min; repeat
//! reminders are the hub's `repeat_interval` now.
//!
//! config: `{ "binary"?, "peers"?: ["server", "phm"], "services"?: ["svc:bili"], "timeout_s"? }`

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::core::{Ctx, Gauge, Tick};
use super::exec::run_cmd;
use crate::model::event::Severity;

const MAC_BINARY: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TsConfig {
    #[serde(default)]
    pub binary: Option<String>,
    #[serde(default)]
    pub peers: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default = "d15")]
    pub timeout_s: u64,
}
fn d15() -> u64 {
    15
}

pub struct Tailscale {
    cfg: TsConfig,
    binary: String,
    running: Option<bool>,
    peers: BTreeMap<String, bool>,
    missing: Option<Vec<String>>,
}

/// Parsed `status --json`: backend running, and per configured peer whether it is online.
pub fn parse_status(v: &Value, peers: &[String]) -> (bool, BTreeMap<String, bool>) {
    let running = v.get("BackendState").and_then(Value::as_str) == Some("Running");
    let empty = serde_json::Map::new();
    let all = v.get("Peer").and_then(Value::as_object).unwrap_or(&empty);
    let mut out = BTreeMap::new();
    for want in peers {
        let w = want.to_ascii_lowercase();
        let online = all.values().find(|p| {
            let host = p.get("HostName").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let dns = p.get("DNSName").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            host == w || dns.split('.').next() == Some(w.as_str())
        });
        out.insert(want.clone(), online.and_then(|p| p.get("Online")).and_then(Value::as_bool).unwrap_or(false));
    }
    (running, out)
}

/// Configured services absent from `debug prefs` → `AdvertiseServices`.
pub fn missing_services(prefs: &Value, want: &[String]) -> Vec<String> {
    let adv: Vec<&str> = prefs.get("AdvertiseServices").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    want.iter().filter(|s| !adv.contains(&s.as_str())).cloned().collect()
}

impl Tailscale {
    pub fn new(cfg: TsConfig) -> Tailscale {
        let binary = cfg.binary.clone().unwrap_or_else(|| {
            if std::path::Path::new(MAC_BINARY).exists() { MAC_BINARY.into() } else { "tailscale".into() }
        });
        Tailscale { cfg, binary, running: None, peers: BTreeMap::new(), missing: None }
    }

    async fn json(&self, args: &[&str]) -> Result<Value, String> {
        let mut argv = vec![self.binary.clone()];
        argv.extend(args.iter().map(|s| s.to_string()));
        let out = run_cmd(&argv, Duration::from_secs(self.cfg.timeout_s.max(1)), 4 << 20).await.map_err(|e| format!("tailscale {}: {e}", args.join(" ")))?;
        if !out.ok() {
            return Err(format!("tailscale {}: exit {:?}: {}", args.join(" "), out.code, out.tail(200)));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("tailscale {}: bad JSON: {e}", args.join(" ")))
    }

    /// Applies one observation; returns events (edge-triggered, nothing on the first sight
    /// except problems that already exist).
    pub fn observe(&mut self, ctx: &Ctx, running: bool, peers: BTreeMap<String, bool>, missing: Option<Vec<String>>) -> Vec<crate::model::event::Event> {
        let mut evs = vec![];
        if self.running != Some(running) && (self.running.is_some() || !running) {
            evs.push(if running {
                ctx.event("tailscale.up", Severity::Info)
            } else {
                ctx.event("tailscale.down", Severity::Error)
            });
        }
        self.running = Some(running);
        let mut g = vec![Gauge::new("tailscale.running", &[], running as u8 as f64)];
        for (name, online) in &peers {
            g.push(Gauge::new("tailscale.peer_online", &[("peer", name)], *online as u8 as f64));
            let prev = self.peers.get(name).copied();
            if prev == Some(*online) || (prev.is_none() && *online) {
                continue;
            }
            let ty = if *online { "tailscale.peer_online" } else { "tailscale.peer_offline" };
            let sev = if *online { Severity::Info } else { Severity::Warning };
            let mut e = ctx.event(ty, sev).data(json!({ "peer": name })).correlation(&format!("tailscale:peer:{name}"));
            e.subject = Some(format!("peer/{name}"));
            evs.push(e);
        }
        self.peers = peers;
        if let Some(m) = missing {
            let prev = self.missing.replace(m.clone());
            let changed = prev.as_ref() != Some(&m);
            if changed && !m.is_empty() {
                evs.push(
                    ctx.event("node.tailscale_service_missing", Severity::Warning)
                        .data(json!({ "missing": m, "expected": self.cfg.services }))
                        .correlation("tailscale:services"),
                );
            } else if changed && prev.is_some_and(|p| !p.is_empty()) {
                evs.push(ctx.event("node.tailscale_service_restored", Severity::Info).data(json!({ "expected": self.cfg.services })).correlation("tailscale:services"));
            }
            g.push(Gauge::new("tailscale.services_missing", &[], m.len() as f64));
        }
        ctx.set_gauges(g);
        evs
    }
}

impl Tick for Tailscale {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let status = self.json(&["status", "--json"]).await?;
        let (running, peers) = parse_status(&status, &self.cfg.peers);
        let missing = if self.cfg.services.is_empty() {
            None
        } else {
            let prefs = self.json(&["debug", "prefs"]).await?;
            Some(missing_services(&prefs, &self.cfg.services))
        };
        for e in self.observe(ctx, running, peers, missing) {
            ctx.send(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_and_prefs() {
        let st = json!({
            "BackendState": "Running",
            "Peer": {
                "k1": {"HostName": "Server", "DNSName": "server.tail.ts.net.", "Online": true},
                "k2": {"HostName": "localhost", "DNSName": "platform.tail.ts.net.", "Online": false}
            }
        });
        let (running, peers) = parse_status(&st, &["server".into(), "platform".into(), "ghost".into()]);
        assert!(running);
        assert_eq!(peers, BTreeMap::from([("server".into(), true), ("platform".into(), false), ("ghost".into(), false)]));
        let prefs = json!({"AdvertiseServices": ["svc:bili"]});
        assert_eq!(missing_services(&prefs, &["svc:bili".into(), "svc:x".into()]), ["svc:x"]);
        assert_eq!(missing_services(&json!({}), &["svc:bili".into()]), ["svc:bili"]);
        assert!(!parse_status(&json!({"BackendState": "Stopped"}), &[]).0);
    }

    #[test]
    fn edge_triggered_events() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("mini".into(), tx, Default::default(), "ts", "tailscale");
        let mut t = Tailscale::new(TsConfig { services: vec!["svc:bili".into()], ..Default::default() });
        let p = |on: bool| BTreeMap::from([("server".to_string(), on)]);
        let ty = |v: Vec<crate::model::event::Event>| v.into_iter().map(|e| e.ty).collect::<Vec<_>>();
        assert!(ty(t.observe(&ctx, true, p(true), Some(vec![]))).is_empty());
        assert!(ty(t.observe(&ctx, true, p(true), Some(vec![]))).is_empty());
        assert_eq!(ty(t.observe(&ctx, true, p(false), Some(vec!["svc:bili".into()]))), ["tailscale.peer_offline", "node.tailscale_service_missing"]);
        assert!(ty(t.observe(&ctx, true, p(false), Some(vec!["svc:bili".into()]))).is_empty());
        assert_eq!(ty(t.observe(&ctx, false, p(true), Some(vec![]))), ["tailscale.down", "tailscale.peer_online", "node.tailscale_service_restored"]);
        assert_eq!(ty(t.observe(&ctx, true, p(true), None)), ["tailscale.up"]);
        // first sight: existing problems are reported
        let mut t2 = Tailscale::new(TsConfig::default());
        assert_eq!(ty(t2.observe(&ctx, false, p(false), Some(vec!["svc:a".into()]))), ["tailscale.down", "tailscale.peer_offline", "node.tailscale_service_missing"]);
    }
}
