//! `service-manager dev docker <sub>`: Phase 0 experiment 4 (Docker events, reconcile, cgroup).
//! JSON on stdout, logs on stderr.

use super::cgroup;
use super::docker::{Client, DEFAULT_SOCK, LABEL};
use super::reconcile::{CState, Reconciler};
use crate::util::{now_ms, rfc3339, self_cpu_us, self_mem_bytes, INFO, WARN};
use lexopt::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::time::{sleep, sleep_until, Instant};

const USAGE: &str = "\
service-manager dev docker <sub> [--sock PATH]

    ping                        Negotiate the API version, print daemon version
    events [--since UNIX] [--until UNIX]
                                Count container events dockerd returns for the window (first/last, by action)
    watch [--seconds N] [--reconcile-s 60] [--disconnect-at S --reconnect-at S]
                                Live event stream + reconcile of containers labeled service-manager.service;
                                one JSON line per event (\"via\":\"stream\"|\"reconcile\"), then a summary.
                                --disconnect-at/--reconnect-at drop the stream between those offsets (seconds)
    stats <container> [--interval-ms 1000]
                                cgroup v2 numbers for a container, CPU % measured over the interval
";

pub fn main(p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let sub = match p.next()? {
        Some(Value(v)) => v.string()?,
        _ => {
            print!("{USAGE}");
            return Ok(2);
        }
    };
    let mut sock = DEFAULT_SOCK.to_string();
    let (mut since, mut until) = (None, None);
    let (mut seconds, mut reconcile_s, mut disc, mut reconn) = (60u64, 60u64, None, None);
    let (mut target, mut interval_ms) = (None, 1000u64);
    while let Some(a) = p.next()? {
        match a {
            Long("sock") => sock = p.value()?.string()?,
            Long("since") => since = Some(p.value()?.parse()?),
            Long("until") => until = Some(p.value()?.parse()?),
            Long("seconds") => seconds = p.value()?.parse()?,
            Long("reconcile-s") => reconcile_s = p.value()?.parse()?,
            Long("disconnect-at") => disc = Some(p.value()?.parse::<u64>()?),
            Long("reconnect-at") => reconn = Some(p.value()?.parse::<u64>()?),
            Long("interval-ms") => interval_ms = p.value()?.parse()?,
            Value(v) if target.is_none() => target = Some(v.string()?),
            other => return Err(other.unexpected()),
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    let c = Client::new(sock);
    let res = rt.block_on(async move {
        match sub.as_str() {
            "ping" => ping(c).await,
            "events" => events(c, since, until).await,
            "watch" => {
                let gap = match (disc, reconn) {
                    (Some(d), Some(r)) if r > d => Some((d, r)),
                    (None, None) => None,
                    _ => return Err("--disconnect-at and --reconnect-at go together, reconnect after disconnect".into()),
                };
                watch(c, seconds, reconcile_s.max(1), gap).await
            }
            "stats" => stats(c, target.ok_or("stats needs a container")?, interval_ms).await,
            other => Err(format!("unknown dev docker command {other:?}")),
        }
    });
    match res {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            Ok(0)
        }
        Err(e) => Err(format!("dev docker: {e}").into()),
    }
}

async fn ping(mut c: Client) -> Result<Value, String> {
    let t0 = std::time::Instant::now();
    let api = c.ping().await?;
    let ping_ms = t0.elapsed().as_secs_f64() * 1e3;
    let v = c.version().await?;
    Ok(json!({"api": api, "ping_ms": ping_ms, "version": v["Version"], "min_api": v["MinAPIVersion"], "os": v["Os"], "kernel": v["KernelVersion"]}))
}

async fn events(mut c: Client, since: Option<i64>, until: Option<i64>) -> Result<Value, String> {
    c.ping().await?;
    let until = until.unwrap_or(now_ms() / 1000);
    let t0 = std::time::Instant::now();
    let mut s = c.events(since, Some(until), None).await?;
    let (mut n, mut first, mut last) = (0u64, Value::Null, Value::Null);
    let mut by_action: BTreeMap<String, u64> = BTreeMap::new();
    while let Some(e) = s.next().await? {
        n += 1;
        *by_action.entry(e.action.clone()).or_default() += 1;
        let v = json!({"time_nano": e.time_nano, "action": e.action, "id": &e.actor.id[..e.actor.id.len().min(12)]});
        if first.is_null() {
            first = v.clone();
        }
        last = v;
    }
    Ok(json!({"since": since, "until": until, "count": n, "by_action": by_action, "first": first, "last": last, "wall_ms": t0.elapsed().as_millis() as u64}))
}

#[derive(Default)]
struct Counters {
    raw_stream: u64,
    by_via: BTreeMap<String, u64>,
    by_kind: BTreeMap<String, u64>,
    reconciles: u64,
}

fn emit(ctr: &mut Counters, via: &str, reason: &str, evs: Vec<Value>) {
    for mut e in evs {
        *ctr.by_via.entry(via.into()).or_default() += 1;
        *ctr.by_kind.entry(e["kind"].as_str().unwrap_or("").into()).or_default() += 1;
        e["via"] = json!(via);
        e["reason"] = json!(reason);
        e["t"] = json!(rfc3339(now_ms()));
        println!("{e}");
    }
}

/// Lists + inspects every labeled container and diffs against the last known state.
async fn reconcile(c: &Client, r: &mut Reconciler, ctr: &mut Counters, reason: &str) -> Result<(), String> {
    let t0 = std::time::Instant::now();
    let list = c.list(LABEL).await?;
    let mut present = HashSet::new();
    for s in &list {
        match c.inspect(&s.id).await {
            Ok(i) => {
                present.insert(i.id.clone());
                let evs = r.observe(&i.id, CState::from(&i));
                emit(ctr, "reconcile", reason, evs);
            }
            Err(e) => crate::log!(WARN, "docker", "inspect {} during reconcile: {e}", s.id),
        }
    }
    let gone = r.remove_missing(&present);
    emit(ctr, "reconcile", reason, gone);
    ctr.reconciles += 1;
    crate::log!(INFO, "docker", "reconcile ({reason}): {} containers in {} ms", list.len(), t0.elapsed().as_millis());
    Ok(())
}

async fn watch(mut c: Client, seconds: u64, reconcile_s: u64, gap: Option<(u64, u64)>) -> Result<Value, String> {
    let t0 = Instant::now();
    let cpu0 = self_cpu_us();
    let deadline = t0 + Duration::from_secs(seconds);
    let mut r = Reconciler::default();
    let mut ctr = Counters::default();
    let (mut connects, mut ping_failures, mut gap_done) = (0u64, 0u64, false);
    let mut outages: Vec<Value> = vec![];
    let mut down_since: Option<Instant> = None;
    let mut backoff = Duration::from_millis(500);
    let mut rss_max = 0u64;
    'outer: while Instant::now() < deadline {
        if let Err(e) = c.ping().await {
            ping_failures += 1;
            down_since.get_or_insert_with(Instant::now);
            crate::log!(WARN, "docker", "ping failed ({e}); retry in {} ms", backoff.as_millis());
            sleep(backoff.min(deadline.saturating_duration_since(Instant::now()))).await;
            backoff = (backoff * 2).min(Duration::from_secs(8));
            continue;
        }
        backoff = Duration::from_millis(500);
        let reason = if connects == 0 { "connect" } else { "reconnect" };
        let since = now_ms() / 1000;
        if let Err(e) = reconcile(&c, &mut r, &mut ctr, reason).await {
            crate::log!(WARN, "docker", "reconcile failed: {e}");
            sleep(Duration::from_secs(1)).await;
            continue;
        }
        let mut es = match c.events(Some(since), None, Some(LABEL)).await {
            Ok(s) => s,
            Err(e) => {
                crate::log!(WARN, "docker", "events subscribe failed: {e}");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if let Some(d) = down_since.take() {
            let ms = d.elapsed().as_millis() as u64;
            outages.push(json!({"down_ms": ms, "ping_failures_total": ping_failures}));
            println!("{}", json!({"marker": "reconnected", "down_ms": ms, "t": rfc3339(now_ms())}));
        }
        connects += 1;
        crate::log!(INFO, "docker", "event stream open (api {}, connect #{connects})", c.api);
        let period = Duration::from_secs(reconcile_s);
        let mut tick = tokio::time::interval_at(Instant::now() + period, period);
        loop {
            rss_max = rss_max.max(self_mem_bytes());
            let disc_at = match gap {
                Some((d, _)) if !gap_done => t0 + Duration::from_secs(d),
                _ => deadline + Duration::from_secs(3600),
            };
            tokio::select! {
                ev = es.next() => match ev {
                    Ok(Some(e)) => {
                        ctr.raw_stream += 1;
                        let reason = format!("event:{}", e.action);
                        match c.inspect(&e.actor.id).await {
                            Ok(i) => {
                                let evs = r.observe(&i.id, CState::from(&i));
                                emit(&mut ctr, "stream", &reason, evs);
                            }
                            Err(err) if err.contains("404") => {
                                let present: HashSet<String> = r.known.keys().filter(|k| **k != e.actor.id).cloned().collect();
                                let gone = r.remove_missing(&present);
                                emit(&mut ctr, "stream", &reason, gone);
                            }
                            Err(err) => crate::log!(WARN, "docker", "inspect after {}: {err}", e.action),
                        }
                    }
                    Ok(None) => {
                        crate::log!(WARN, "docker", "event stream ended");
                        break;
                    }
                    Err(err) => {
                        crate::log!(WARN, "docker", "event stream error: {err}");
                        break;
                    }
                },
                _ = tick.tick() => {
                    if let Err(e) = reconcile(&c, &mut r, &mut ctr, "periodic").await {
                        crate::log!(WARN, "docker", "periodic reconcile failed: {e}");
                    }
                }
                _ = sleep_until(disc_at) => {
                    gap_done = true;
                    drop(es);
                    let (d, rc) = gap.unwrap_or_default();
                    println!("{}", json!({"marker": "simulated_disconnect", "seconds": rc - d, "t": rfc3339(now_ms())}));
                    crate::log!(INFO, "docker", "simulated disconnect until +{rc} s");
                    sleep_until((t0 + Duration::from_secs(rc)).min(deadline)).await;
                    continue 'outer;
                }
                _ = sleep_until(deadline) => break 'outer,
            }
        }
        down_since.get_or_insert_with(Instant::now);
    }
    let cpu_us = self_cpu_us() - cpu0;
    let wall = t0.elapsed().as_secs_f64();
    Ok(json!({
        "summary": true,
        "seconds": wall,
        "api": c.api,
        "connects": connects,
        "reconnects": connects.saturating_sub(1),
        "ping_failures": ping_failures,
        "outages": outages,
        "reconciles": ctr.reconciles,
        "raw_stream_events": ctr.raw_stream,
        "events_by_via": ctr.by_via,
        "events_by_kind": ctr.by_kind,
        "suppressed_duplicates": r.suppressed_duplicates,
        "containers_known": r.known.len(),
        "rss_bytes_end": self_mem_bytes(),
        "rss_bytes_max": rss_max,
        "cpu_us": cpu_us,
        "cpu_share": cpu_us as f64 / 1e6 / wall.max(1e-9),
    }))
}

async fn stats(mut c: Client, target: String, interval_ms: u64) -> Result<Value, String> {
    c.ping().await?;
    let i = c.inspect(&target).await?;
    if i.state.pid <= 0 {
        return Err(format!("{target} is not running"));
    }
    let a = cgroup::sample(i.state.pid)?;
    let t = std::time::Instant::now();
    sleep(Duration::from_millis(interval_ms)).await;
    let b = cgroup::sample(i.state.pid)?;
    let dt_us = t.elapsed().as_micros() as f64;
    let cpu_pct = (b.cpu_usage_usec.saturating_sub(a.cpu_usage_usec)) as f64 / dt_us * 100.0;
    Ok(json!({
        "container": i.name.trim_start_matches('/'),
        "pid": i.state.pid,
        "interval_ms": dt_us / 1e3,
        "cpu_percent": cpu_pct,
        "memory_used_mib": b.memory_used as f64 / 1048576.0,
        "memory_current_mib": b.memory_current as f64 / 1048576.0,
        "sample": b,
    }))
}
