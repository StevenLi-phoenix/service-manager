//! `service-manager hub`: HTTP API, event store, frame store, alerting and sinks.
//! Owner: hub-core (everything here except `alert/`) and hub-alerts (`alert/`).
//!
//! Contract between hub-core and hub-alerts (see `alert/mod.rs`):
//! - hub-core owns `<data>/hub.db` and its tables `events`, `specs`, `tokens`, `commands`,
//!   `idempotency`, `nodes`; frames live in `FrameStore` (`<data>/frames.db`).
//! - `events` schema (fixed, hub-alerts reads it):
//!   `events(seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, time_ms INTEGER NOT NULL,
//!   type TEXT NOT NULL, node TEXT, service TEXT, severity INTEGER NOT NULL, json TEXT NOT NULL)`
//!   where `json` is the full CloudEvent with `seq` filled in.
//! - hub-core calls `AlertEngine::on_event` for every newly stored event (not for replays' threshold
//!   evaluation), `on_frame` for every live frame, and `tick` every 5 s; the events they return are
//!   stored like any other event (and fed back to `on_event`).
//! - Sinks run as their own task (`alert::sinks::run`) with their own SQLite connection to hub.db.
//! - `AlertEngine` lives behind the hub's `std::sync::Mutex` (axum needs `Send`), so it must be `Send`.
//!
//! hub-core layout: `core` (state, ingestion, commands, declarations), `db` (hub.db schema and
//! queries; also `hub_meta` and `frame_columns`), `api` (HTTP), `auth` (tokens and scopes).

pub mod alert;
mod api;
mod auth;
mod core;
mod db;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lexopt::prelude::*;

use crate::log;
use crate::util::{ERROR, INFO, WARN, now_ms};

const USAGE: &str = "\
service-manager hub — metrics, events, alerts and the management API

USAGE:
    service-manager hub [--listen ADDR:PORT ...] [--data DIR] [--sinks log|dsh,notify,log] [--rules FILE]
                        [--keep raw=7d,5m=90d,1h=730d,events=30d,event-rows=200000]
    service-manager hub token create --scope SCOPE [--scope SCOPE ...] [--name NAME] [--expires 30d] [--data DIR]
    service-manager hub token list [--json] [--data DIR]
    service-manager hub token revoke <id|name> [--data DIR]

Defaults: listen on 127.0.0.1:8790 and the node's tailnet IPv4 (port 8790); data in <state>/hub;
sinks `log`; retention as shown (any subset of keys may be given to --keep).
Scopes: admin, read, events, logs, processes, operate[:id,...], deploy[:id,...], ingest:<source>, node:<name>.
";

pub const DEFAULT_PORT: u16 = 8790;

fn default_data() -> PathBuf {
    crate::paths::state_dir().join("hub")
}

/// `--keep raw=2d,5m=30d,1h=365d,events=30d,event-rows=50000`.
fn parse_keep(s: &str, k: &mut core::Retention) -> Result<(), String> {
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (key, v) = part.split_once('=').ok_or_else(|| format!("--keep {part}: expected key=value"))?;
        let ms = || duration_ms(v).filter(|&m| m > 0).ok_or_else(|| format!("--keep {key}={v}: expected a duration like 7d"));
        match key {
            "raw" => k.raw_ms = ms()?,
            "5m" => k.m5_ms = ms()?,
            "1h" => k.h1_ms = ms()?,
            "events" => k.events_ms = ms()?,
            "event-rows" => k.event_rows = v.parse().ok().filter(|&n: &i64| n > 0).ok_or_else(|| format!("--keep event-rows={v}: expected a positive count"))?,
            _ => return Err(format!("--keep: unknown key {key:?} (raw, 5m, 1h, events, event-rows)")),
        }
    }
    Ok(())
}

fn ensure_dir(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
}

/// `tailscale ip -4`, first line; None when tailscale is absent, slow or not logged in.
fn tailnet_ip() -> Option<IpAddr> {
    let mut child = std::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().next()?.trim().parse().ok()
}

fn duration_ms(s: &str) -> Option<i64> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    Some(
        n * match unit {
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        },
    )
}

pub fn main(p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let mut listen: Vec<SocketAddr> = Vec::new();
    let mut data: Option<PathBuf> = None;
    let mut sinks = vec!["log".to_string()];
    let mut rules: Option<PathBuf> = None;
    let mut keep = core::Retention::default();
    while let Some(a) = p.next()? {
        match a {
            Value(v) if v == "token" => return token_main(p),
            Long("listen") => {
                let v = p.value()?.string()?;
                listen.push(v.parse().map_err(|_| format!("--listen {v}: expected ADDR:PORT"))?);
            }
            Long("data") => data = Some(p.value()?.into()),
            Long("sinks") => {
                sinks = p.value()?.string()?.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
            }
            Long("rules") => rules = Some(p.value()?.into()),
            Long("keep") => parse_keep(&p.value()?.string()?, &mut keep)?,
            Long("help") | Short('h') => {
                print!("{USAGE}");
                return Ok(0);
            }
            other => return Err(other.unexpected()),
        }
    }
    for s in &sinks {
        if !["log", "dsh", "notify"].contains(&s.as_str()) {
            return Err(format!("--sinks: unknown sink {s:?} (log, dsh, notify)").into());
        }
    }
    if listen.is_empty() {
        listen.push(SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)));
        match tailnet_ip() {
            Some(ip) => listen.push(SocketAddr::new(ip, DEFAULT_PORT)),
            None => log!(INFO, "hub", "no tailnet IPv4 (tailscale ip -4 failed); listening on loopback only"),
        }
    }
    let data = data.unwrap_or_else(default_data);
    if let Err(e) = ensure_dir(&data) {
        log!(ERROR, "hub", "data dir {}: {e}", data.display());
        return Ok(1);
    }
    log!(
        INFO,
        "hub",
        "retention: raw {} d, 5m {} d, 1h {} d, events {} d / {} rows",
        keep.raw_ms / 86_400_000,
        keep.m5_ms / 86_400_000,
        keep.h1_ms / 86_400_000,
        keep.events_ms / 86_400_000,
        keep.event_rows
    );
    let cfg = core::Config { listen, data, sinks, rules, flush_ms: 30_000, keep };
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            log!(ERROR, "hub", "runtime: {e}");
            return Ok(1);
        }
    };
    Ok(rt.block_on(serve(cfg)))
}

async fn serve(cfg: core::Config) -> i32 {
    let hub = match core::Hub::open(&cfg) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            log!(ERROR, "hub", "open {}: {e}", cfg.data.display());
            return 1;
        }
    };
    tokio::spawn(alert::sinks::run(alert::sinks::SinkConfig {
        db_path: cfg.data.join("hub.db"),
        enabled: cfg.sinks.clone(),
        state_dir: cfg.data.clone(),
    }));
    tokio::spawn(ticker(hub.clone(), cfg.flush_ms));
    tokio::spawn(retention(hub.clone()));
    let app = api::router(hub.clone());
    let mut bound = 0;
    for addr in &cfg.listen {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                let local = l.local_addr().map(|a| a.to_string()).unwrap_or_default();
                log!(INFO, "hub", "listening on {local}");
                bound += 1;
                let app = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(l, app).await {
                        log!(ERROR, "hub", "server on {local}: {e}");
                    }
                });
            }
            Err(e) => log!(if addr.ip().is_loopback() { ERROR } else { WARN }, "hub", "bind {addr}: {e}"),
        }
    }
    if bound == 0 {
        log!(ERROR, "hub", "no listener could be bound");
        return 1;
    }
    log!(INFO, "hub", "started (data {}, sinks {})", cfg.data.display(), cfg.sinks.join(","));
    shutdown_signal().await;
    // Long-polls and SSE streams are not waited for: buffered frames are the only state to save.
    let n = hub.lock().flush();
    match n {
        Ok(n) => log!(INFO, "hub", "stopping; flushed {n} buffered frames"),
        Err(e) => log!(ERROR, "hub", "stopping; final frame flush failed: {e}"),
    }
    0
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => return std::future::pending().await,
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// Every 5 s: node liveness, alert tick, command expiry; group commit of frames when due.
async fn ticker(hub: Arc<core::Hub>, flush_ms: i64) {
    let mut iv = tokio::time::interval(Duration::from_secs(5));
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        iv.tick().await;
        let now = now_ms();
        let t0 = std::time::Instant::now();
        let (res, flushed) = {
            let mut g = hub.lock();
            let res = g.tick(now);
            let flushed = if g.flush_due(now, flush_ms) { Some(g.flush()) } else { None };
            (res, flushed)
        };
        match res {
            Ok((n, expired)) => {
                if n > 0 {
                    hub.events_tick.notify_waiters();
                }
                if expired {
                    hub.results_tick.notify_waiters();
                }
            }
            Err(e) => log!(ERROR, "hub", "tick: {e}"),
        }
        if let Some(Err(e)) = flushed {
            log!(ERROR, "hub", "frame flush: {e}");
        }
        let ms = t0.elapsed().as_millis();
        if ms > 200 {
            log!(WARN, "hub", "tick took {ms} ms");
        }
    }
}

/// Hourly retention in small batches, sleeping briefly between them.
async fn retention(hub: Arc<core::Hub>) {
    let mut iv = tokio::time::interval(Duration::from_secs(3600));
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        iv.tick().await;
        let now = now_ms();
        let t0 = std::time::Instant::now();
        let mut steps = 0;
        loop {
            let more = hub.lock().prune_step(now);
            steps += 1;
            match more {
                Ok(true) if steps < 10_000 => tokio::time::sleep(Duration::from_millis(20)).await,
                Ok(_) => break,
                Err(e) => {
                    log!(ERROR, "hub", "retention: {e}");
                    break;
                }
            }
        }
        if let Err(e) = hub.lock().prune_misc(now) {
            log!(ERROR, "hub", "retention: {e}");
        }
        log!(INFO, "hub", "retention pass: {steps} steps in {} ms", t0.elapsed().as_millis());
    }
}

// ---- token admin ----

fn token_main(p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let sub = match p.next()? {
        Some(Value(v)) => v.string()?,
        _ => return Err("hub token: create | list | revoke".into()),
    };
    let mut data: Option<PathBuf> = None;
    let mut scopes: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut expires: Option<i64> = None;
    let mut json = false;
    let mut target: Option<String> = None;
    while let Some(a) = p.next()? {
        match a {
            Long("data") => data = Some(p.value()?.into()),
            Long("scope") if sub == "create" => scopes.push(p.value()?.string()?),
            Long("name") if sub == "create" => name = Some(p.value()?.string()?),
            Long("expires") if sub == "create" => {
                let v = p.value()?.string()?;
                expires = Some(duration_ms(&v).ok_or(format!("--expires {v}: e.g. 90m, 12h, 30d"))?);
            }
            Long("json") if sub == "list" => json = true,
            Value(v) if sub == "revoke" && target.is_none() => target = Some(v.string()?),
            other => return Err(other.unexpected()),
        }
    }
    let data = data.unwrap_or_else(default_data);
    if let Err(e) = ensure_dir(&data) {
        return Err(format!("data dir {}: {e}", data.display()).into());
    }
    let conn = db::open(&data.join("hub.db")).map_err(|e| format!("open hub.db: {e}"))?;
    let now = now_ms();
    match sub.as_str() {
        "create" => {
            if scopes.is_empty() {
                return Err("token create needs at least one --scope".into());
            }
            for s in &scopes {
                auth::check_scope(s)?;
            }
            let token = auth::new_token();
            let hash = auth::hash_token(&token);
            let id = hash[..12].to_string();
            let name = name.unwrap_or_else(|| format!("token-{id}"));
            let row = db::TokenRow {
                id: id.clone(),
                name: name.clone(),
                scopes: scopes.clone(),
                created_ms: now,
                expires_ms: expires.map(|e| now + e),
                revoked_ms: None,
            };
            db::token_insert(&conn, &hash, &row).map_err(|e| format!("store token: {e}"))?;
            log!(INFO, "hub", "created token {id} ({name}) scopes {}", scopes.join(" "));
            println!("{token}");
            Ok(0)
        }
        "list" => {
            let rows = db::token_list(&conn).map_err(|e| format!("list tokens: {e}"))?;
            if json {
                let v: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({ "id": r.id, "name": r.name, "scopes": r.scopes, "created_ms": r.created_ms,
                                            "expires_ms": r.expires_ms, "revoked_ms": r.revoked_ms })
                    })
                    .collect();
                println!("{}", serde_json::Value::Array(v));
            } else {
                println!("{:<12}  {:<24}  {:<8}  {:<24}  SCOPES", "ID", "NAME", "STATE", "CREATED");
                for r in rows {
                    let state = if r.revoked_ms.is_some() {
                        "revoked"
                    } else if r.expires_ms.is_some_and(|e| e <= now) {
                        "expired"
                    } else {
                        "active"
                    };
                    println!("{:<12}  {:<24}  {:<8}  {:<24}  {}", r.id, r.name, state, crate::util::rfc3339(r.created_ms), r.scopes.join(" "));
                }
            }
            Ok(0)
        }
        "revoke" => {
            let t = target.ok_or("token revoke needs an id or name")?;
            let n = db::token_revoke(&conn, &t, now).map_err(|e| format!("revoke: {e}"))?;
            if n == 0 {
                eprintln!("service-manager: no active token with id or name {t:?}");
                return Ok(1);
            }
            log!(INFO, "hub", "revoked {n} token(s) matching {t}");
            Ok(0)
        }
        other => Err(format!("hub token: unknown subcommand {other:?} (create, list, revoke)").into()),
    }
}
