//! `service-manager events [-f] [--after SEQ] [--type T] [--node N] [--service S] [--min-severity L]`.
//!
//! Without `-f`: one page of events (oldest first). With `-f`: long-polls
//! `GET /v1/events?after=<cursor>&wait=30` forever. The cursor is the highest `seq` printed, so a
//! dropped connection or a hub restart resumes exactly after the last printed event (no gaps, no
//! duplicates). When the hub answers 410 (cursor older than its retention), the follower restarts
//! from the latest seq and says so: on stderr, and with `--json` also as a stdout line
//! `{"notice":"cursor_expired",...}` (events are the lines that have `specversion`).

use std::time::Duration;

use hyper::{Method, StatusCode};
use serde_json::{json, Value};

use super::config::{check, Hub};
use super::{field, items, parse_args, Args, CtlError};

const WAIT_S: u64 = 30;

pub fn run(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["after", "type", "node", "service", "min-severity", "limit"], &["follow|f"])?;
    if !a.pos.is_empty() {
        return Err(CtlError::Usage(format!("events takes no positional arguments (got {:?})", a.pos)));
    }
    let hub = Hub::connect(&a)?;
    let after = a.num::<i64>("after")?;
    let limit = a.num::<u32>("limit")?.unwrap_or(if a.flag("follow") { 100 } else { 50 });
    if let Some(sev) = a.val("min-severity") {
        if !["debug", "info", "warning", "error", "critical"].contains(&sev) {
            return Err(CtlError::Usage(format!("--min-severity {sev:?}: expected debug|info|warning|error|critical")));
        }
    }
    if a.flag("follow") {
        follow(&hub, &a, after, limit)
    } else {
        let mut q = filters(&a);
        if let Some(s) = after {
            q.push(("after", s.to_string()));
        }
        q.push(("limit", limit.to_string()));
        q.push(("wait", "0".into()));
        let v = hub.get("/v1/events", &q)?;
        let evs = items(&v, &["events", "items"]);
        if a.json() {
            for e in &evs {
                println!("{e}");
            }
        } else if evs.is_empty() {
            eprintln!("no events (latest seq {})", field(&v, &["seq", "last_seq", "latest_seq"]));
        } else {
            for e in &evs {
                println!("{}", human(e));
            }
        }
        Ok(())
    }
}

fn filters(a: &Args) -> Vec<(&'static str, String)> {
    let mut q = Vec::new();
    for (k, opt) in [("type", "type"), ("node", "node"), ("service", "service"), ("min_severity", "min-severity")] {
        if let Some(v) = a.val(opt) {
            q.push((k, v.to_string()));
        }
    }
    q
}

/// One event as a single human line.
pub fn human(e: &Value) -> String {
    let who = match (e.get("node").and_then(Value::as_str), e.get("service").and_then(Value::as_str)) {
        (Some(n), Some(s)) => format!("{n}/{s}"),
        (Some(n), None) => n.to_string(),
        (None, Some(s)) => s.to_string(),
        (None, None) => field(e, &["source"]),
    };
    let mut data = e.get("data").cloned().unwrap_or(Value::Null);
    if let Some(o) = data.as_object_mut() {
        o.remove("links");
    }
    let mut d = if data.is_null() || data == json!({}) { String::new() } else { data.to_string() };
    if d.len() > 160 {
        let mut cut = 160;
        while !d.is_char_boundary(cut) {
            cut -= 1;
        }
        d.truncate(cut);
        d.push('…');
    }
    format!(
        "#{:<7} {} {:<8} {:<24} {:<22} {d}",
        field(e, &["seq"]),
        field(e, &["time"]),
        field(e, &["severity"]).to_uppercase(),
        field(e, &["type"]),
        who
    )
    .trim_end()
    .to_string()
}

fn seq_of(e: &Value) -> Option<i64> {
    e.get("seq").and_then(Value::as_i64)
}

/// Latest seq the hub has assigned (used to start following "from now" and after a 410).
fn latest_seq(hub: &Hub) -> Result<Option<i64>, CtlError> {
    let v = hub.get("/v1/events", &[("limit", "0".into()), ("wait", "0".into())])?;
    Ok(v.get("seq").or_else(|| v.get("last_seq")).or_else(|| v.get("latest_seq")).and_then(Value::as_i64))
}

fn notice(json_out: bool, v: Value, text: String) {
    eprintln!("service-manager events: {text}");
    if json_out {
        println!("{v}");
    }
}

fn follow(hub: &Hub, a: &Args, after: Option<i64>, limit: u32) -> Result<(), CtlError> {
    let json_out = a.json();
    let mut cursor = match after {
        Some(s) => s,
        None => latest_seq(hub)?.unwrap_or(0),
    };
    let mut backoff = 1u64;
    let mut outage: Option<String> = None;
    loop {
        let mut q = filters(a);
        q.push(("after", cursor.to_string()));
        q.push(("limit", limit.to_string()));
        q.push(("wait", WAIT_S.to_string()));
        let r = hub.client.call(Method::GET, "/v1/events", &q, None, Some(Duration::from_secs(WAIT_S + 15)));
        let resp = match r {
            Ok(resp) if resp.status.is_server_error() => Err(format!("HTTP {}", resp.status.as_u16())),
            Ok(resp) => Ok(resp),
            Err(e) => Err(e.to_string()),
        };
        let resp = match resp {
            Ok(r) => r,
            Err(msg) => {
                if outage.is_none() {
                    eprintln!("service-manager events: hub unreachable ({msg}); retrying, will resume after seq {cursor}");
                }
                outage = Some(msg);
                std::thread::sleep(Duration::from_secs(backoff));
                backoff = (backoff * 2).min(30);
                continue;
            }
        };
        if outage.take().is_some() {
            eprintln!("service-manager events: reconnected; resuming after seq {cursor}");
        }
        backoff = 1;
        if resp.status == StatusCode::GONE {
            let body = resp.json().unwrap_or(Value::Null);
            let earliest = body.get("earliest_seq").or_else(|| body.get("oldest_seq")).and_then(Value::as_i64);
            let latest = match latest_seq(hub)? {
                Some(l) => l,
                None => body.get("latest_seq").and_then(Value::as_i64).unwrap_or(earliest.map(|e| e - 1).unwrap_or(cursor)),
            };
            notice(
                json_out,
                json!({"notice": "cursor_expired", "after": cursor, "earliest_seq": earliest, "resumed_after": latest, "missed": true}),
                format!(
                    "cursor {cursor} is older than the hub's retention (earliest available: {}); events in between are lost. Restarting from the latest seq {latest}",
                    earliest.map(|e| e.to_string()).unwrap_or_else(|| "unknown".into())
                ),
            );
            cursor = latest;
            continue;
        }
        check(&resp, "/v1/events")?;
        let v = resp.json().map_err(|e| CtlError::failed(e, "compare `service-manager version` with the hub's"))?;
        for e in items(&v, &["events", "items"]) {
            let Some(s) = seq_of(&e) else { continue };
            if s <= cursor {
                continue; // already printed (replayed page)
            }
            if json_out {
                println!("{e}");
            } else {
                println!("{}", human(&e));
            }
            cursor = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_line() {
        let e = json!({"seq": 7, "time": "2026-12-13T02:31:07.412Z", "severity": "error", "type": "service.crashed",
                       "node": "mini", "service": "asr", "data": {"exit_code": 1, "links": {"x": 1}}});
        let l = human(&e);
        assert!(l.starts_with("#7 "), "{l}");
        assert!(l.contains("ERROR") && l.contains("mini/asr") && l.contains("exit_code") && !l.contains("links"));
    }
}
