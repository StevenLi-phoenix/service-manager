//! HTTP API (architecture §4 controller protocol, §10 query/operate). JSON in and out; errors are
//! `{"error": "..."}` with a meaningful status.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout, timeout_at};

use super::auth::{Auth, hash_token, hex};
use super::core::{COMMAND_TTL_MS, Decl, Hub, sanitize_json};
use super::db::{self, EventFilter};
use crate::log;
use crate::model::event::{Event, Severity, Trust, sanitize_untrusted, ulid};
use crate::model::proto::{CommandBody, CommandResult, Hello, Push};
use crate::model::spec::{NodeSpec, ServiceSpec};
use crate::store::Tier;
use crate::util::{DEBUG, ERROR, now_ms, valid_id};

type H = Arc<Hub>;
type Q = Query<HashMap<String, String>>;

#[derive(Debug)]
pub struct ApiErr(pub StatusCode, pub String);

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiErr {
    fn from(e: rusqlite::Error) -> Self {
        log!(ERROR, "http", "database: {e}");
        ApiErr(StatusCode::INTERNAL_SERVER_ERROR, format!("database: {e}"))
    }
}

fn err(code: u16, msg: impl Into<String>) -> ApiErr {
    ApiErr(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), msg.into())
}

fn deny(scope: &str) -> ApiErr {
    err(403, format!("token lacks scope {scope}"))
}

type R = Result<Response, ApiErr>;

fn ok(v: Value) -> R {
    Ok(Json(v).into_response())
}

fn status_json(code: u16, v: Value) -> Response {
    (StatusCode::from_u16(code).unwrap_or(StatusCode::OK), Json(v)).into_response()
}

pub fn router(hub: H) -> Router {
    Router::new()
        .route("/healthz", get(|| async { Json(json!({ "ok": true })) }))
        .route("/v1/controller/hello", post(controller_hello))
        .route("/v1/controller/push", post(controller_push))
        .route("/v1/controller/commands", get(controller_commands))
        .route("/v1/controller/results", post(controller_results))
        .route("/v1/state", get(state))
        .route("/v1/events", get(events))
        .route("/v1/events/stream", get(events_stream))
        .route("/v1/metrics/query", get(metrics_query))
        .route("/v1/metrics/catalog", get(metrics_catalog))
        .route("/v1/alerts", get(alerts))
        .route("/v1/alerts/{fp}", get(alert_one))
        .route("/v1/alerts/{fp}/ack", post(alert_ack))
        .route("/v1/silences", get(silences).post(silence_add))
        .route("/v1/silences/{id}", axum::routing::delete(silence_delete))
        .route("/v1/nodes", get(nodes))
        .route("/v1/nodes/{name}", get(node_one))
        .route("/v1/nodes/{name}/processes", get(node_processes).post(node_processes))
        .route("/v1/services", get(services))
        .route("/v1/services/{id}", get(service_one).delete(service_delete))
        .route("/v1/services/{id}/{action}", get(service_action).post(service_action))
        .route("/v1/services/{id}/actions/{action}", post(service_action_alias))
        .route("/v1/sources", get(sources))
        .route("/v1/specs", get(specs))
        .route("/v1/commands/{id}", get(command_one))
        .route("/v1/apply", post(apply))
        .route("/v1/secrets/{id}", get(secret_check))
        .route("/v1/secrets/{id}/{name}", post(secret_set))
        .route("/v1/ingest/events", post(ingest))
        .route("/escalate", post(escalate))
        .layer(DefaultBodyLimit::max(16 << 20))
        .layer(axum::middleware::from_fn(log_req))
        .with_state(hub)
}

async fn log_req(req: Request, next: Next) -> Response {
    let (m, p, t0) = (req.method().clone(), req.uri().path().to_string(), std::time::Instant::now());
    let resp = next.run(req).await;
    log!(DEBUG, "http", "{m} {p} {} {} ms", resp.status().as_u16(), t0.elapsed().as_millis());
    resp
}

// ---- helpers ----

fn authenticate(h: &H, headers: &HeaderMap) -> Result<Auth, ApiErr> {
    let raw = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    let token = raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer ")).map(str::trim).unwrap_or("");
    if token.is_empty() {
        return Err(err(401, "missing bearer token"));
    }
    let hash = hash_token(token);
    let row = { db::token_by_hash(&h.lock().db, &hash)? };
    let Some(row) = row else { return Err(err(401, "unknown token")) };
    if row.revoked_ms.is_some() {
        return Err(err(401, "token revoked"));
    }
    if row.expires_ms.is_some_and(|e| e <= now_ms()) {
        return Err(err(401, "token expired"));
    }
    Ok(Auth::from_row(hash, row))
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiErr> {
    serde_json::from_slice(body).map_err(|e| err(400, format!("bad JSON body: {e}")))
}

/// Largest `step` (seconds) accepted by the metrics query: ten years.
const MAX_STEP_S: i64 = 10 * 366 * 86_400;

fn q_i64(q: &HashMap<String, String>, k: &str) -> Result<Option<i64>, ApiErr> {
    match q.get(k).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => v.parse().map(Some).map_err(|_| err(400, format!("{k}: expected an integer"))),
    }
}

/// `now`, a Unix ms integer, or relative `-90s`, `-30m`, `-6h`, `-7d`.
fn parse_time(s: &str, now: i64) -> Option<i64> {
    if s == "now" {
        return Some(now);
    }
    if let Some(rel) = s.strip_prefix('-') {
        let (num, unit) = rel.split_at(rel.find(|c: char| !c.is_ascii_digit())?);
        let n: i64 = num.parse().ok()?;
        let mult = match unit {
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        return Some(now - n * mult);
    }
    s.parse().ok()
}

fn severity_from(s: &str) -> Option<Severity> {
    match s {
        "debug" => Some(Severity::Debug),
        "info" => Some(Severity::Info),
        "warning" | "warn" => Some(Severity::Warning),
        "error" => Some(Severity::Error),
        "critical" | "crit" => Some(Severity::Critical),
        _ => s.parse::<i64>().ok().map(Severity::from_i64),
    }
}

fn the_node(a: &Auth, q: &HashMap<String, String>) -> Result<String, ApiErr> {
    let nodes = a.nodes();
    match q.get("node") {
        Some(n) if a.is_node(n) => Ok(n.clone()),
        Some(n) => Err(err(403, format!("token is not an controller token for node {n}"))),
        None if nodes.len() == 1 => Ok(nodes[0].to_string()),
        None if nodes.is_empty() => Err(deny("node:<name>")),
        None => Err(err(400, "token covers several nodes: pass ?node=")),
    }
}

// ---- controller protocol ----

async fn controller_hello(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    let hello: Hello = parse_json(&body)?;
    if !a.is_node(&hello.node) {
        return Err(err(403, format!("token is not an controller token for node {}", hello.node)));
    }
    if !valid_id(&hello.node) {
        return Err(err(400, "bad node name"));
    }
    let (resp, n) = h.lock().hello(hello, now_ms())?;
    if n > 0 {
        h.events_tick.notify_waiters();
    }
    let code = if resp.accepted { 200 } else { 409 };
    Ok(status_json(code, serde_json::to_value(resp).unwrap_or(Value::Null)))
}

async fn controller_push(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    let push: Push = parse_json(&body)?;
    if !a.is_node(&push.node) {
        return Err(err(403, format!("token is not an controller token for node {}", push.node)));
    }
    let (resp, n) = h.lock().push(push, now_ms())?;
    if n > 0 {
        h.events_tick.notify_waiters();
    }
    ok(serde_json::to_value(resp).unwrap_or(Value::Null))
}

async fn controller_commands(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    let node = the_node(&a, &q)?;
    let after = q_i64(&q, "after")?.unwrap_or(0);
    let wait = q_i64(&q, "wait")?.unwrap_or(25).clamp(0, 25);
    let deadline = Instant::now() + Duration::from_secs(wait as u64);
    loop {
        let n = h.commands_tick.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        let (cmds, expired) = {
            let mut g = h.lock();
            let before = g.seq_head;
            let c = g.commands_for(&node, after, now_ms())?;
            (c, g.seq_head != before)
        };
        if expired {
            h.events_tick.notify_waiters();
            h.results_tick.notify_waiters();
        }
        if !cmds.is_empty() {
            return ok(serde_json::to_value(cmds).unwrap_or(Value::Null));
        }
        if timeout_at(deadline, n).await.is_err() {
            return ok(json!([]));
        }
    }
}

async fn controller_results(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    let r: CommandResult = parse_json(&body)?;
    if a.nodes().is_empty() {
        return Err(deny("node:<name>"));
    }
    let nodes: Vec<String> = a.nodes().iter().map(|s| s.to_string()).collect();
    let stored = h.lock().result(&nodes, r, now_ms()).map_err(|(c, m)| err(c, m))?;
    h.results_tick.notify_waiters();
    h.events_tick.notify_waiters();
    ok(json!({ "stored": stored }))
}

// ---- query ----

fn services_view(h: &H, now: i64, only_node: Option<&str>) -> Result<Vec<Value>, ApiErr> {
    let g = h.lock();
    let specs = db::specs_latest_all(&g.db)?;
    let mut out: Vec<Value> = Vec::new();
    let mut idx: HashMap<(String, String), usize> = HashMap::new();
    for s in specs.iter().filter(|s| s.kind == "service" && !s.deleted) {
        let desired = s.body.as_ref().and_then(|b| b.get("desired")).cloned().unwrap_or(json!("running"));
        idx.insert((s.node.clone(), s.id.clone()), out.len());
        out.push(json!({
            "id": s.id, "node": s.node, "declared": true, "desired": desired, "spec_revision": s.revision,
            "runtime": s.body.as_ref().and_then(|b| b.get("runtime")),
            "schedule": s.body.as_ref().and_then(|b| b.get("schedule")),
        }));
    }
    for (node, rt) in &g.nodes {
        let Some(snap) = &rt.snapshot else { continue };
        for st in &snap.services {
            let i = match idx.get(&(node.clone(), st.id.clone())) {
                Some(i) => *i,
                None => {
                    out.push(json!({ "id": st.id, "node": node, "declared": false, "desired": st.desired }));
                    out.len() - 1
                }
            };
            let o = out[i].as_object_mut().expect("object");
            o.insert("managed".into(), json!(st.managed));
            o.insert("runtime_state".into(), json!(st.runtime_state));
            o.insert("health".into(), json!(st.health));
            o.insert("pid".into(), json!(st.pid));
            o.insert("restarts".into(), json!(st.restarts));
            o.insert("last_exit".into(), json!(st.last_exit));
            o.insert("started_at_ms".into(), json!(st.started_at_ms));
            o.insert("applied_revision".into(), json!(st.spec_revision));
            o.insert("last_run_ms".into(), json!(st.last_run_ms));
            o.insert("last_success_ms".into(), json!(st.last_success_ms));
            o.insert("status_ms".into(), json!(rt.snapshot_ms));
        }
    }
    for v in out.iter_mut() {
        let node = v["node"].as_str().unwrap_or("").to_string();
        let rt = g.nodes.get(&node);
        let state = rt.map(|r| r.state.clone()).unwrap_or_else(|| "unknown".into());
        let o = v.as_object_mut().expect("object");
        o.insert("node_state".into(), json!(state));
        o.insert("stale".into(), json!(rt.is_none_or(|r| r.stale(now))));
        if !o.contains_key("runtime_state") {
            o.insert("runtime_state".into(), json!("unknown"));
            o.insert("health".into(), json!("unknown"));
        } else if state != "online" {
            // Node unreachable: the last observation is history, not the current state.
            let last = o.insert("runtime_state".into(), json!("unknown"));
            o.insert("last_runtime_state".into(), last.unwrap_or(Value::Null));
        }
    }
    if let Some(n) = only_node {
        out.retain(|v| v["node"] == n);
    }
    out.sort_by(|a, b| (a["node"].as_str(), a["id"].as_str()).cmp(&(b["node"].as_str(), b["id"].as_str())));
    Ok(out)
}

fn sources_view(h: &H) -> Vec<Value> {
    let g = h.lock();
    let mut out = Vec::new();
    for (node, rt) in &g.nodes {
        if let Some(s) = &rt.snapshot {
            for src in &s.sources {
                let mut v = serde_json::to_value(src).unwrap_or(Value::Null);
                v["node"] = json!(node);
                out.push(v);
            }
        }
    }
    out
}

fn firing(list: Value) -> Value {
    match list {
        Value::Array(a) => Value::Array(a.into_iter().filter(|x| x.get("state").and_then(|s| s.as_str()) == Some("firing")).collect()),
        other => other,
    }
}

async fn state(State(h): State<H>, headers: HeaderMap) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let now = now_ms();
    let services = services_view(&h, now, None)?;
    let sources = sources_view(&h);
    let g = h.lock();
    let nodes: Vec<Value> = g.nodes.iter().map(|(n, rt)| rt.summary(n, now)).collect();
    let alerts = firing(g.alerts.list(&g.db));
    ok(json!({
        "hub_time_ms": now, "head_seq": g.seq_head,
        "nodes": nodes, "services": services, "sources": sources, "alerts": alerts,
    }))
}

fn event_filter(q: &HashMap<String, String>) -> Result<EventFilter, ApiErr> {
    let min_severity = match q.get("min_severity").filter(|s| !s.is_empty()) {
        Some(s) => Some(severity_from(s).ok_or_else(|| err(400, "min_severity: debug|info|warning|error|critical"))?.as_i64()),
        None => None,
    };
    let nonempty = |k: &str| q.get(k).filter(|s| !s.is_empty()).cloned();
    Ok(EventFilter {
        after: q_i64(q, "after")?,
        ty: nonempty("type"),
        node: nonempty("node"),
        service: nonempty("service"),
        min_severity,
        limit: q_i64(q, "limit")?.unwrap_or(100).clamp(1, 1000),
    })
}

fn gone(h: &H, after: i64) -> Option<ApiErr> {
    let g = h.lock();
    (after < g.pruned_through).then(|| {
        err(410, format!("cursor {after} is older than retention; earliest available seq is {}", g.pruned_through + 1))
    })
}

fn gone_response(h: &H, after: i64) -> Option<Response> {
    gone(h, after).map(|e| {
        let earliest = h.lock().pruned_through + 1;
        status_json(410, json!({ "error": e.1, "earliest_seq": earliest }))
    })
}

async fn events(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.events() {
        return Err(deny("events"));
    }
    let f = event_filter(&q)?;
    if let Some(after) = f.after
        && let Some(r) = gone_response(&h, after)
    {
        return Ok(r);
    }
    let wait = q_i64(&q, "wait")?.unwrap_or(0).clamp(0, 30);
    let deadline = Instant::now() + Duration::from_secs(wait as u64);
    loop {
        let n = h.events_tick.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        let (rows, head) = {
            let g = h.lock();
            (db::events_query(&g.db, &f)?, g.seq_head)
        };
        if !rows.is_empty() || f.after.is_none() || wait == 0 || !wait_notify_pinned(n, deadline).await {
            let next = if rows.len() as i64 >= f.limit {
                rows.last().map(|r| r.0).unwrap_or(head)
            } else {
                head.max(f.after.unwrap_or(0))
            };
            let evs: Vec<Value> = rows.into_iter().filter_map(|(_, j)| serde_json::from_str(&j).ok()).collect();
            return ok(json!({ "events": evs, "next": next, "head": head }));
        }
    }
}

async fn wait_notify_pinned(n: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>, deadline: Instant) -> bool {
    timeout_at(deadline, n).await.is_ok()
}

async fn events_stream(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.events() {
        return Err(deny("events"));
    }
    let mut f = event_filter(&q)?;
    if let Some(last) = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok()) {
        f.after = Some(last);
    }
    let after = match f.after {
        Some(a) => a,
        None => h.lock().seq_head,
    };
    if let Some(r) = gone_response(&h, after) {
        return Ok(r);
    }
    f.after = Some(after);
    f.limit = 100;
    log!(DEBUG, "http", "sse subscriber {} ({}) from seq {after}", a.name, a.id);
    let stream = futures_util::stream::unfold((h, f, VecDeque::<(i64, String)>::new()), |(h, mut f, mut buf)| async move {
        loop {
            if let Some((seq, j)) = buf.pop_front() {
                let ev = SseEvent::default().id(seq.to_string()).data(j);
                return Some((Ok::<_, Infallible>(ev), (h, f, buf)));
            }
            let n = h.events_tick.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            let rows = {
                let g = h.lock();
                db::events_query(&g.db, &f)
            };
            match rows {
                Ok(rows) if !rows.is_empty() => {
                    f.after = rows.last().map(|r| r.0);
                    buf.extend(rows);
                }
                Ok(_) => {
                    let _ = timeout(Duration::from_secs(30), n).await;
                }
                Err(e) => {
                    log!(ERROR, "http", "sse query: {e}");
                    return None;
                }
            }
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))).into_response())
}

fn series_key(q: &HashMap<String, String>) -> Result<String, ApiErr> {
    if let Some(s) = q.get("series").filter(|s| !s.is_empty()) {
        return Ok(s.clone());
    }
    let metric = q.get("metric").filter(|s| !s.is_empty()).ok_or_else(|| err(400, "series= or metric= is required"))?;
    let mut labels: Vec<(String, String)> = Vec::new();
    if let Some(l) = q.get("labels").filter(|s| !s.is_empty()) {
        for kv in l.split(',') {
            let (k, v) = kv.split_once('=').ok_or_else(|| err(400, "labels: k=v,k2=v2"))?;
            labels.push((k.to_string(), v.to_string()));
        }
    }
    if let Some(s) = q.get("service").filter(|s| !s.is_empty()) {
        labels.push(("service".into(), s.clone()));
    }
    labels.sort();
    let mut key = metric.clone();
    for (k, v) in labels {
        key.push_str(&format!("|{k}={v}"));
    }
    Ok(key)
}

async fn metrics_query(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let node = q.get("node").ok_or_else(|| err(400, "node= is required"))?.clone();
    let key = series_key(&q)?;
    let now = now_ms();
    let bad = |k: &str| err(400, format!("{k}: now, Unix ms, or -<n>{{s,m,h,d}}"));
    let from = match q.get("from") {
        Some(s) => parse_time(s, now).ok_or_else(|| bad("from"))?,
        None => now - 3_600_000,
    };
    let to = match q.get("to") {
        Some(s) => parse_time(s, now).ok_or_else(|| bad("to"))?,
        None => now + 1,
    };
    if to <= from {
        return Err(err(400, "to must be after from"));
    }
    let tier = match q.get("resolution").map(String::as_str) {
        Some("raw") => Tier::Raw,
        Some("5m") => Tier::M5,
        Some("1h") => Tier::H1,
        Some(_) => return Err(err(400, "resolution: raw|5m|1h")),
        None => Tier::for_span(to - from),
    };
    let t0 = std::time::Instant::now();
    let (mut pts, stale) = {
        let mut g = h.lock();
        let Some(rt) = g.nodes.get(&node) else { return Err(err(404, format!("unknown node {node}"))) };
        let stale = rt.stale(now);
        let nid = g.node_id_if_known(&node)?;
        let mut pts = g.frames.query(nid, &key, from, to, tier)?;
        if tier == Tier::Raw {
            pts.extend(g.pending_points(nid, &key, from, to));
            pts.sort_by_key(|p| p.0);
            pts.dedup_by_key(|p| p.0);
        }
        (pts, stale)
    };
    if let Some(step) = q_i64(&q, "step")?.filter(|s| *s > 0) {
        // Bounded so `step * 1000` cannot wrap (to 0 → `rem_euclid` panic, which aborts the hub).
        if step > MAX_STEP_S {
            return Err(err(400, format!("step: at most {MAX_STEP_S} s")));
        }
        let w = step * 1000;
        let mut agg: Vec<(i64, Option<f32>)> = Vec::new();
        let mut acc: Option<(i64, f64, u32)> = None;
        for (ts, v) in pts {
            let b = ts - ts.rem_euclid(w);
            if acc.is_some_and(|x| x.0 != b) {
                let (bb, s, n) = acc.take().expect("some");
                agg.push((bb, (n > 0).then(|| (s / n as f64) as f32)));
            }
            let e = acc.get_or_insert((b, 0.0, 0));
            if let Some(v) = v {
                e.1 += v as f64;
                e.2 += 1;
            }
        }
        if let Some((bb, s, n)) = acc {
            agg.push((bb, (n > 0).then(|| (s / n as f64) as f32)));
        }
        pts = agg;
    }
    let resolution = match tier {
        Tier::Raw => "raw",
        Tier::M5 => "5m",
        Tier::H1 => "1h",
    };
    log!(DEBUG, "http", "metrics {node} {key} {resolution} {} points in {} ms", pts.len(), t0.elapsed().as_millis());
    let points: Vec<Value> = pts.into_iter().map(|(t, v)| json!([t, v])).collect();
    ok(json!({ "node": node, "series": key, "from": from, "to": to, "resolution": resolution, "stale": stale, "points": points }))
}

async fn metrics_catalog(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let mut g = h.lock();
    let names: Vec<String> = match q.get("node").filter(|s| !s.is_empty()) {
        Some(n) if g.nodes.contains_key(n) => vec![n.clone()],
        Some(n) => return Err(err(404, format!("unknown node {n}"))),
        None => g.nodes.keys().cloned().collect(),
    };
    let mut out = Vec::new();
    for n in names {
        let caps = g.nodes.get(&n).and_then(|rt| rt.hello.as_ref()?.get("capabilities").cloned()).unwrap_or(json!([]));
        let series: Vec<Value> = match g.latest_schema(&n)? {
            Some(s) => s
                .columns
                .iter()
                .map(|c| json!({ "key": c.key(), "name": c.name, "labels": c.labels, "unit": c.unit, "kind": c.kind }))
                .collect(),
            None => Vec::new(),
        };
        out.push(json!({ "node": n, "series": series, "capabilities": caps }));
    }
    ok(json!(out))
}

async fn alerts(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let list = {
        let g = h.lock();
        g.alerts.list(&g.db)
    };
    let list = match (q.get("state"), list) {
        (Some(s), Value::Array(v)) => Value::Array(v.into_iter().filter(|x| x.get("state").and_then(|y| y.as_str()) == Some(s)).collect()),
        (_, l) => l,
    };
    ok(list)
}

async fn alert_one(State(h): State<H>, headers: HeaderMap, Path(fp): Path<String>) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let list = {
        let g = h.lock();
        g.alerts.list(&g.db)
    };
    list.as_array()
        .and_then(|v| v.iter().find(|x| x.get("fingerprint").and_then(|f| f.as_str()) == Some(&fp)).cloned())
        .map(|v| Json(v).into_response())
        .ok_or_else(|| err(404, format!("no alert {fp}")))
}

async fn alert_ack(State(h): State<H>, headers: HeaderMap, Path(fp): Path<String>, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.operate_any() {
        return Err(deny("operate"));
    }
    let sig = request_sig("POST", &format!("/v1/alerts/{fp}/ack"), &body);
    let h2 = h.clone();
    let by = a.name.clone();
    idempotent(&h, &a, &headers, sig, move |_op| async move {
        let mut g = h2.lock();
        let g = &mut *g;
        match g.alerts.ack(&g.db, &fp, &by) {
            Ok(v) => Ok(Outcome::new(200, v)),
            Err(e) => Err(err(404, e)),
        }
    })
    .await
}

async fn silences(State(h): State<H>, headers: HeaderMap) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let g = h.lock();
    ok(g.alerts.silence_list(&g.db))
}

async fn silence_add(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.operate_any() {
        return Err(deny("operate"));
    }
    let mut v: Value = parse_json(&body)?;
    if v.get("created_by").is_none() && v.is_object() {
        v["created_by"] = json!(a.name);
    }
    let sig = request_sig("POST", "/v1/silences", &body);
    let h2 = h.clone();
    idempotent(&h, &a, &headers, sig, move |_op| async move {
        let mut g = h2.lock();
        let g = &mut *g;
        match g.alerts.silence_add(&g.db, &v) {
            Ok(s) => Ok(Outcome::new(201, s)),
            Err(e) => Err(err(400, e)),
        }
    })
    .await
}

async fn silence_delete(State(h): State<H>, headers: HeaderMap, Path(id): Path<String>) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.operate_any() {
        return Err(deny("operate"));
    }
    let mut g = h.lock();
    let g = &mut *g;
    match g.alerts.silence_delete(&g.db, &id) {
        Ok(()) => ok(json!({ "deleted": id })),
        Err(e) => Err(err(404, e)),
    }
}

async fn nodes(State(h): State<H>, headers: HeaderMap) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let now = now_ms();
    let g = h.lock();
    ok(json!(g.nodes.iter().map(|(n, rt)| rt.summary(n, now)).collect::<Vec<_>>()))
}

async fn node_one(State(h): State<H>, headers: HeaderMap, Path(name): Path<String>) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let now = now_ms();
    let services = services_view(&h, now, Some(&name))?;
    let g = h.lock();
    let rt = g.nodes.get(&name).ok_or_else(|| err(404, format!("unknown node {name}")))?;
    let mut v = rt.summary(&name, now);
    v["capabilities"] = rt.hello.as_ref().and_then(|x| x.get("capabilities").cloned()).unwrap_or(json!([]));
    v["sources"] = json!(rt.snapshot.as_ref().map(|s| s.sources.clone()).unwrap_or_default());
    v["services"] = json!(services);
    v["spec_revision"] = json!(db::spec_node_revision(&g.db, &name)?);
    ok(v)
}

async fn services(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    ok(json!(services_view(&h, now_ms(), q.get("node").map(String::as_str))?))
}

async fn service_one(State(h): State<H>, headers: HeaderMap, Path(id): Path<String>) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    let views: Vec<Value> = services_view(&h, now_ms(), None)?.into_iter().filter(|v| v["id"] == id.as_str()).collect();
    let g = h.lock();
    let spec = db::spec_latest(&g.db, "service", &id)?;
    if views.is_empty() && spec.is_none() {
        return Err(err(404, format!("unknown service {id}")));
    }
    let recent = db::events_query(&g.db, &EventFilter { service: Some(id.clone()), limit: 20, ..Default::default() })?;
    let recent: Vec<Value> = recent.into_iter().filter_map(|(_, j)| serde_json::from_str(&j).ok()).collect();
    ok(json!({ "id": id, "status": views, "spec": spec.map(|s| s.to_json()), "recent_events": recent }))
}

async fn sources(State(h): State<H>, headers: HeaderMap) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.read() {
        return Err(deny("read"));
    }
    ok(json!(sources_view(&h)))
}

async fn specs(State(h): State<H>, headers: HeaderMap, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    // Controllers may read their own node's declarations (resync after spec_revision mismatch).
    let node_filter: Option<String> = if a.read() {
        q.get("node").cloned()
    } else if !a.nodes().is_empty() {
        Some(the_node(&a, &q)?)
    } else {
        return Err(deny("read"));
    };
    let g = h.lock();
    let rows = match (q.get("kind"), q.get("id")) {
        (Some(k), Some(id)) if q.get("history").is_some_and(|v| v == "1" || v == "true") => db::spec_history(&g.db, k, id)?,
        _ => db::specs_latest_all(&g.db)?,
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| node_filter.as_ref().is_none_or(|n| &r.node == n))
        .filter(|r| q.get("kind").is_none_or(|k| &r.kind == k))
        .filter(|r| q.get("id").is_none_or(|i| &r.id == i))
        .collect();
    let revision = match &node_filter {
        Some(n) => db::spec_node_revision(&g.db, n)?,
        None => db::spec_max_revision(&g.db)?,
    };
    ok(json!({ "revision": revision, "specs": rows.iter().map(|r| r.to_json()).collect::<Vec<_>>() }))
}

async fn command_one(State(h): State<H>, headers: HeaderMap, Path(id): Path<i64>) -> R {
    let a = authenticate(&h, &headers)?;
    if !(a.read() || a.operate_any() || a.logs() || a.processes()) {
        return Err(deny("read"));
    }
    let row = { db::command_get(&h.lock().db, id)? }.ok_or_else(|| err(404, format!("no command {id}")))?;
    // The result of a logs or processes command carries what those scopes guard, so it needs that
    // scope (read alone must not see it); other commands need read or an operate scope.
    match row.kind.as_str() {
        "logs" if !a.logs() => return Err(deny("logs")),
        "processes" if !a.processes() => return Err(deny("processes")),
        "logs" | "processes" => {}
        _ if !(a.read() || a.operate_any()) => return Err(deny("read")),
        _ => {}
    }
    ok(json!({
        "id": row.id, "node": row.node, "kind": row.kind, "operation": row.operation, "state": row.state,
        "created_ms": row.created_ms, "expires_ms": row.expires_ms, "body": row.body, "result": row.result,
    }))
}

// ---- operate ----

pub struct Outcome {
    status: u16,
    body: Value,
    command_id: Option<i64>,
}

impl Outcome {
    fn new(status: u16, body: Value) -> Outcome {
        Outcome { status, body, command_id: None }
    }
}

fn request_sig(method: &str, path: &str, body: &[u8]) -> String {
    format!("{method} {path} {}", hex(&Sha256::digest(body)))
}

/// Idempotency-Key handling (architecture §10.4): the first request runs `f(operation id)`;
/// a retry with the same key and token gets the stored response for 24 h. A stored "pending"
/// command response is refreshed from the command's result when one has arrived since.
async fn idempotent<F, Fut>(h: &H, a: &Auth, headers: &HeaderMap, sig: String, f: F) -> R
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Outcome, ApiErr>>,
{
    let key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        let o = f(ulid(now_ms())).await?;
        return Ok(status_json(o.status, o.body));
    };
    if key.len() > 200 || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(err(400, "Idempotency-Key: at most 200 printable ASCII characters"));
    }
    {
        let g = h.lock();
        if let Some(row) = db::idem_get(&g.db, &key, &a.hash)? {
            if row.request != sig {
                return Err(err(422, "Idempotency-Key was used for a different request"));
            }
            let Some(status) = row.status else {
                return Err(err(409, "a request with this Idempotency-Key is still running"));
            };
            let mut status = status;
            let mut body: Value = row.body.as_deref().and_then(|b| serde_json::from_str(b).ok()).unwrap_or(Value::Null);
            if status == 202
                && let Some(cid) = row.command_id
            {
                let cmd = db::command_get(&g.db, cid)?;
                if cmd.as_ref().is_some_and(|c| c.result.is_some()) {
                    let o = command_outcome(cid, cmd);
                    db::idem_finish(&g.db, &key, &a.hash, o.status, &o.body.to_string(), Some(cid))?;
                    (status, body) = (o.status, o.body);
                }
            }
            let mut r = status_json(status, body);
            r.headers_mut().insert("idempotent-replayed", HeaderValue::from_static("true"));
            return Ok(r);
        }
        db::idem_begin(&g.db, &key, &a.hash, &sig, now_ms())?;
    }
    match f(key.clone()).await {
        Ok(o) => {
            db::idem_finish(&h.lock().db, &key, &a.hash, o.status, &o.body.to_string(), o.command_id)?;
            Ok(status_json(o.status, o.body))
        }
        Err(e) => {
            // Failed requests are not remembered: fixing the request and retrying with the same key works.
            db::idem_abort(&h.lock().db, &key, &a.hash)?;
            Err(e)
        }
    }
}

fn command_outcome(cid: i64, row: Option<db::CommandRow>) -> Outcome {
    let Some(row) = row else { return Outcome::new(404, json!({ "error": format!("no command {cid}") })) };
    let base = json!({ "command_id": cid, "node": row.node, "kind": row.kind, "operation": row.operation });
    let mut o = match &row.result {
        Some(r) => {
            let st = r.get("status").and_then(|s| s.as_str()).unwrap_or("error");
            let code = match st {
                "ok" => 200,
                "rejected" => 409,
                "expired" => 504,
                _ => 502,
            };
            let mut b = base;
            b["status"] = json!(st);
            b["message"] = r.get("message").cloned().unwrap_or(Value::Null);
            b["output"] = r.get("output").cloned().unwrap_or(Value::Null);
            Outcome::new(code, b)
        }
        None => {
            let mut b = base;
            b["status"] = json!("pending");
            b["message"] = json!(format!(
                "no result yet; GET /v1/commands/{cid} or retry with the same Idempotency-Key"
            ));
            Outcome::new(202, b)
        }
    };
    o.command_id = Some(cid);
    o
}

async fn wait_result(h: &H, id: i64, wait: Duration) -> Result<Option<db::CommandRow>, ApiErr> {
    let deadline = Instant::now() + wait;
    loop {
        let n = h.results_tick.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        let row = { db::command_get(&h.lock().db, id)? };
        if row.as_ref().is_none_or(|r| r.result.is_some()) || !wait_notify_pinned(n, deadline).await {
            return Ok(row);
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Enqueue, wait for the controller's answer (up to `wait`), and turn it into an Outcome.
async fn run_command(h: &H, node: &str, body: CommandBody, service: Option<&str>, op: &str, by: &str, audit: bool, wait: Duration) -> Result<Outcome, ApiErr> {
    let kind = serde_json::to_value(&body).ok().and_then(|v| v.get("kind")?.as_str().map(String::from)).unwrap_or_default();
    let cid = {
        let mut g = h.lock();
        let cid = g.enqueue(node, body, Some(op), by, COMMAND_TTL_MS, now_ms())?;
        if audit {
            g.audit_requested(node, &kind, service, cid, op, by)?;
        }
        cid
    };
    h.commands_tick.notify_waiters();
    if audit {
        h.events_tick.notify_waiters();
    }
    let row = wait_result(h, cid, wait).await?;
    Ok(command_outcome(cid, row))
}

fn wait_param(q: &HashMap<String, String>) -> Result<Duration, ApiErr> {
    Ok(Duration::from_secs(q_i64(q, "wait")?.unwrap_or(30).clamp(0, 60) as u64))
}

fn service_node(h: &H, id: &str) -> Result<String, ApiErr> {
    if !valid_id(id) {
        return Err(err(400, format!("bad service id {id:?}")));
    }
    h.lock().service_node(id)?.ok_or_else(|| err(404, format!("unknown service {id}")))
}

async fn service_action_alias(state: State<H>, headers: HeaderMap, path: Path<(String, String)>, q: Q, body: Bytes) -> R {
    service_action(state, Method::POST, headers, path, q, body).await
}

async fn service_action(State(h): State<H>, method: Method, headers: HeaderMap, Path((id, action)): Path<(String, String)>, Query(q): Q, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    match action.as_str() {
        "start" | "stop" | "restart" if method == Method::POST => {
            if !a.operate(&id) {
                return Err(deny(&format!("operate:{id}")));
            }
            let node = service_node(&h, &id)?;
            let wait = wait_param(&q)?;
            let sig = request_sig("POST", &format!("/v1/services/{id}/{action}"), &body);
            let cmd = match action.as_str() {
                "start" => CommandBody::Start { id: id.clone() },
                "stop" => CommandBody::Stop { id: id.clone() },
                _ => CommandBody::Restart { id: id.clone() },
            };
            let h2 = h.clone();
            let by = a.name.clone();
            idempotent(&h, &a, &headers, sig, move |op| async move {
                run_command(&h2, &node, cmd, Some(&id), &op, &by, true, wait).await
            })
            .await
        }
        "logs" => {
            if !a.logs() {
                return Err(deny("logs"));
            }
            let node = service_node(&h, &id)?;
            let p: Value = if method == Method::POST && !body.is_empty() { parse_json(&body)? } else { json!({}) };
            let num = |k: &str| -> Result<Option<i64>, ApiErr> {
                match p.get(k) {
                    Some(v) if !v.is_null() => v.as_i64().map(Some).ok_or_else(|| err(400, format!("{k}: integer"))),
                    _ => q_i64(&q, k),
                }
            };
            let since_ms = match (num("since_ms")?, q.get("since")) {
                (Some(s), _) => Some(s),
                (None, Some(s)) => Some(parse_time(s, now_ms()).ok_or_else(|| err(400, "since: Unix ms or -<n>{s,m,h,d}"))?),
                _ => None,
            };
            let grep = p.get("grep").and_then(|g| g.as_str()).map(String::from).or_else(|| q.get("grep").cloned());
            if grep.as_ref().is_some_and(|g| g.len() > 200) {
                return Err(err(400, "grep: at most 200 bytes"));
            }
            let cmd = CommandBody::Logs {
                id: id.clone(),
                tail: num("tail")?.unwrap_or(200).clamp(1, 10_000) as u32,
                since_ms,
                grep,
                max_bytes: num("max_bytes")?.unwrap_or(64 << 10).clamp(1024, 1 << 20) as u32,
            };
            let o = run_command(&h, &node, cmd, Some(&id), &ulid(now_ms()), &a.name, false, wait_param(&q)?).await?;
            Ok(status_json(o.status, o.body))
        }
        _ => Err(err(404, format!("unknown action {action} (start, stop, restart: POST; logs: GET or POST)"))),
    }
}

async fn node_processes(State(h): State<H>, method: Method, headers: HeaderMap, Path(name): Path<String>, Query(q): Q, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.processes() {
        return Err(deny("processes"));
    }
    if !h.lock().nodes.contains_key(&name) {
        return Err(err(404, format!("unknown node {name}")));
    }
    let p: Value = if method == Method::POST && !body.is_empty() { parse_json(&body)? } else { json!({}) };
    let sort = p.get("sort").and_then(|s| s.as_str()).map(String::from).or_else(|| q.get("sort").cloned()).unwrap_or_else(|| "memory".into());
    if sort.is_empty() || sort.len() > 16 || !sort.bytes().all(|c| c.is_ascii_lowercase() || c == b'_') {
        return Err(err(400, "sort: e.g. memory, cpu"));
    }
    let limit = match p.get("limit").and_then(|l| l.as_i64()) {
        Some(l) => l,
        None => q_i64(&q, "limit")?.unwrap_or(20),
    }
    .clamp(1, 200) as u32;
    let o = run_command(&h, &name, CommandBody::Processes { sort, limit }, None, &ulid(now_ms()), &a.name, false, wait_param(&q)?).await?;
    Ok(status_json(o.status, o.body))
}

async fn apply(State(h): State<H>, headers: HeaderMap, Query(q): Q, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    let v: Value = parse_json(&body)?;
    let decl = if v.get("id").is_some() {
        let s: ServiceSpec = serde_json::from_value(v).map_err(|e| err(400, format!("service declaration: {e}")))?;
        s.validate().map_err(|e| err(422, e))?;
        if !valid_id(&s.node) {
            return Err(err(422, format!("{}: bad node name {:?}", s.id, s.node)));
        }
        if !a.deploy(&s.id) {
            return Err(deny(&format!("deploy:{}", s.id)));
        }
        Decl::Service(Box::new(s))
    } else {
        let n: NodeSpec = serde_json::from_value(v).map_err(|e| err(400, format!("node declaration: {e}")))?;
        if !valid_id(&n.node) {
            return Err(err(422, format!("bad node name {:?}", n.node)));
        }
        let mut seen = std::collections::HashSet::new();
        for s in &n.sources {
            if s.id.is_empty() || s.id.len() > 64 || !seen.insert(s.id.clone()) {
                return Err(err(422, format!("{}: source ids must be unique, non-empty, ≤ 64 bytes ({:?})", n.node, s.id)));
            }
        }
        if !a.admin() {
            return Err(deny("admin"));
        }
        Decl::Node(n)
    };
    let dry_run = q.get("dry_run").is_some_and(|v| v == "1" || v == "true");
    if dry_run {
        let r = h.lock().apply(decl, true, &a.name, "dry-run", now_ms())?;
        return ok(r);
    }
    let sig = request_sig("POST", "/v1/apply", &body);
    let h2 = h.clone();
    let by = a.name.clone();
    idempotent(&h, &a, &headers, sig, move |op| async move {
        let r = h2.lock().apply(decl, false, &by, &op, now_ms())?;
        h2.commands_tick.notify_waiters();
        h2.events_tick.notify_waiters();
        Ok(Outcome::new(200, r))
    })
    .await
}

async fn service_delete(State(h): State<H>, headers: HeaderMap, Path(id): Path<String>) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.deploy(&id) {
        return Err(deny(&format!("deploy:{id}")));
    }
    let sig = request_sig("DELETE", &format!("/v1/services/{id}"), b"");
    let h2 = h.clone();
    let by = a.name.clone();
    idempotent(&h, &a, &headers, sig, move |op| async move {
        let r = h2.lock().remove_service(&id, &by, &op, now_ms())?;
        let r = r.ok_or_else(|| err(404, format!("service {id} is not declared")))?;
        h2.commands_tick.notify_waiters();
        h2.events_tick.notify_waiters();
        Ok(Outcome::new(200, r))
    })
    .await
}

async fn secret_set(State(h): State<H>, headers: HeaderMap, Path((id, name)): Path<(String, String)>, Query(q): Q, body: Bytes) -> R {
    use base64::Engine;
    let a = authenticate(&h, &headers)?;
    if !a.admin() {
        return Err(deny("admin"));
    }
    if !crate::launch::valid_secret_name(&name) {
        return Err(err(400, format!("bad secret name {name:?} (^[A-Z_][A-Z0-9_]{{0,63}}$)")));
    }
    if body.is_empty() || body.len() > 64 << 10 {
        return Err(err(400, "secret value must be 1 byte to 64 KiB"));
    }
    let node = match q.get("node") {
        Some(n) if valid_id(n) => n.clone(),
        Some(_) => return Err(err(400, "bad node name")),
        None => service_node(&h, &id)?,
    };
    let json_body = headers.get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("application/json"));
    let value_b64 = if json_body {
        let v: Value = serde_json::from_slice(&body).map_err(|_| err(400, "bad JSON body (expected {\"value\": ...} or {\"value_b64\": ...})"))?;
        match (v.get("value_b64").and_then(|x| x.as_str()), v.get("value").and_then(|x| x.as_str())) {
            (Some(b), _) => {
                base64::engine::general_purpose::STANDARD.decode(b).map_err(|_| err(400, "value_b64 is not base64"))?;
                b.to_string()
            }
            (None, Some(s)) => base64::engine::general_purpose::STANDARD.encode(s.as_bytes()),
            _ => return Err(err(400, "expected {\"value\": ...} or {\"value_b64\": ...}")),
        }
    } else {
        base64::engine::general_purpose::STANDARD.encode(&body)
    };
    // The value is not part of the idempotency signature: nothing derived from it is stored.
    let sig = format!("POST /v1/secrets/{id}/{name} node={node}");
    let wait = wait_param(&q)?;
    let h2 = h.clone();
    let by = a.name.clone();
    idempotent(&h, &a, &headers, sig, move |op| async move {
        run_command(&h2, &node, CommandBody::SecretSet { id: id.clone(), name, value_b64 }, Some(&id), &op, &by, true, wait).await
    })
    .await
}

/// `GET /v1/secrets/<id>`: names of the secrets present on the service's node (never values).
async fn secret_check(State(h): State<H>, headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.admin() {
        return Err(deny("admin"));
    }
    let node = match q.get("node") {
        Some(n) if valid_id(n) => n.clone(),
        Some(_) => return Err(err(400, "bad node name")),
        None => service_node(&h, &id)?,
    };
    let wait = wait_param(&q)?;
    let o = run_command(&h, &node, CommandBody::SecretCheck { id: id.clone() }, Some(&id), &ulid(now_ms()), &a.name, false, wait).await?;
    Ok(status_json(o.status, o.body))
}

// ---- ingest ----

/// `POST /v1/ingest/events`: one CloudEvent or an array (≤ 100). `type` must be
/// `external.<source>.<...>` and the token needs `ingest:<source>`.
async fn ingest(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    if body.len() > 1 << 20 {
        return Err(err(413, "body larger than 1 MiB"));
    }
    let v: Value = parse_json(&body)?;
    let items = match v {
        Value::Array(a) => a,
        o @ Value::Object(_) => vec![o],
        _ => return Err(err(400, "expected a CloudEvent object or an array of them")),
    };
    if items.len() > 100 {
        return Err(err(413, "at most 100 events per request"));
    }
    let now = now_ms();
    let mut evs = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let ty = it.get("type").and_then(|t| t.as_str()).ok_or_else(|| err(400, format!("event {i}: type is required")))?;
        let mut parts = ty.splitn(3, '.');
        let (pre, src, rest) = (parts.next(), parts.next(), parts.next());
        let (Some("external"), Some(src), Some(rest)) = (pre, src, rest) else {
            return Err(err(400, format!("event {i}: type must be external.<source>.<type>")));
        };
        let ok_word = |s: &str| !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c));
        if !ok_word(src) || !ok_word(rest) {
            return Err(err(400, format!("event {i}: type words are [a-z0-9._-]")));
        }
        if !a.ingest(src) {
            return Err(deny(&format!("ingest:{src}")));
        }
        let sev = it.get("severity").and_then(|s| s.as_str()).and_then(severity_from).unwrap_or(Severity::Warning);
        let mut ev = Event::new(ty, &format!("/service-manager/hub/ingest/{src}"), sev);
        ev.trust = Trust::External;
        if let Some(id) = it.get("id").and_then(|x| x.as_str())
            && !id.is_empty()
            && id.len() <= 64
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        {
            ev.id = format!("ext-{src}-{id}");
        }
        if let Some(t) = it.get("time").and_then(|x| x.as_str()).and_then(crate::model::event::parse_rfc3339_ms) {
            ev.time = crate::util::rfc3339(t);
        } else {
            ev.time = crate::util::rfc3339(now);
        }
        if let Some(n) = it.get("node").and_then(|x| x.as_str()).filter(|n| valid_id(n)) {
            ev.node = Some(n.into());
        }
        if let Some(s) = it.get("service").and_then(|x| x.as_str()).filter(|s| valid_id(s)) {
            ev = ev.service(s);
        }
        ev.data = json!({ "untrusted": {
            "source": it.get("source").map(|s| sanitize_json(s, 0)),
            "subject": it.get("subject").map(|s| sanitize_json(s, 0)),
            "data": it.get("data").map(|d| sanitize_json(d, 0)),
        }});
        if serde_json::to_vec(&ev).map(|b| b.len()).unwrap_or(usize::MAX) > 64 << 10 {
            return Err(err(413, format!("event {i}: larger than 64 KiB after sanitizing")));
        }
        evs.push(ev);
    }
    let ids: Vec<String> = evs.iter().map(|e| e.id.clone()).collect();
    let n = h.lock().store_events(evs)?;
    if n > 0 {
        h.events_tick.notify_waiters();
    }
    log!(DEBUG, "http", "ingest by {} ({}): {n} new of {}", a.name, a.id, ids.len());
    Ok(status_json(202, json!({ "accepted": n, "duplicates": ids.len() - n.min(ids.len()), "ids": ids })))
}

/// AMS `warn` compatibility (`POST /escalate`, payload of tools/warn): becomes an
/// `external.warn` event. Token scope `ingest:warn`. Same key within the hour = duplicate.
async fn escalate(State(h): State<H>, headers: HeaderMap, body: Bytes) -> R {
    let a = authenticate(&h, &headers)?;
    if !a.ingest("warn") {
        return Err(deny("ingest:warn"));
    }
    if body.len() > 64 << 10 {
        return Err(err(413, "body too large"));
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| err(400, "body is not JSON"))?;
    let w = parse_warn(&v).map_err(|e| err(400, e))?;
    let now = now_ms();
    let sev = match w.severity.as_str() {
        "info" => Severity::Info,
        "error" => Severity::Error,
        "crit" => Severity::Critical,
        _ => Severity::Warning,
    };
    let mut ev = Event::new("external.warn", "/service-manager/hub/escalate", sev);
    ev.trust = Trust::External;
    let digest = hex(&Sha256::digest(format!("{}|{}|{}", w.origin, w.key, now / 3_600_000).as_bytes()));
    ev.id = format!("warn-{}", &digest[..26]);
    ev.subject = Some(format!("warn/{}", w.origin));
    ev.time = crate::util::rfc3339(w.occurred_at.unwrap_or(now));
    ev.data = json!({
        "origin": w.origin, "severity": w.severity,
        "untrusted": { "title": w.title, "text": w.text, "url": w.url, "subject": w.subject, "key": w.key },
    });
    let n = h.lock().store_events(vec![ev])?;
    if n > 0 {
        h.events_tick.notify_waiters();
        log!(crate::util::INFO, "http", "escalate {} {} ({}): accepted", w.origin, w.severity, w.key);
    }
    Ok(status_json(202, json!({ "outcome": if n > 0 { "accepted" } else { "duplicate" } })))
}

struct Warn {
    origin: String,
    severity: String,
    title: String,
    key: String,
    subject: String,
    text: String,
    url: Option<String>,
    occurred_at: Option<i64>,
}

fn one_line(v: &Value, field: &str, limit: usize) -> Result<String, String> {
    let s = v.as_str().ok_or_else(|| format!("{field} must be a string"))?;
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(sanitize_untrusted(&collapsed, limit).trim_end_matches('…').to_string())
}

/// Mirrors `ams.external.parse_payload`.
fn parse_warn(v: &Value) -> Result<Warn, String> {
    let o = v.as_object().ok_or("body must be a JSON object")?;
    let mut origin = o.get("origin").and_then(|x| x.as_str()).map(String::from);
    let mut severity = o.get("severity").and_then(|x| x.as_str()).map(String::from);
    if let Some(kind) = o.get("kind") {
        let kind = kind.as_str().ok_or("kind must be a string")?;
        let parts: Vec<&str> = kind.split('.').collect();
        if parts.len() < 3 || parts[0] != "warn" {
            return Err("kind must be warn.<origin>.<severity>".into());
        }
        origin = origin.or_else(|| Some(parts[1..parts.len() - 1].join(".")));
        severity = severity.or_else(|| Some(parts[parts.len() - 1].to_string()));
    }
    let origin = origin.filter(|s| !s.is_empty()).ok_or("origin is required (or kind warn.<origin>.<severity>)")?;
    let word_ok = |w: &str| {
        let b = w.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
            && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
    };
    if origin.len() > 80 || !origin.split('.').all(word_ok) {
        return Err("origin must be dotted lowercase words of [a-z0-9_-]".into());
    }
    let severity = severity.unwrap_or_else(|| "warn".into());
    if !["info", "warn", "error", "crit"].contains(&severity.as_str()) {
        return Err("severity must be one of info|warn|error|crit".into());
    }
    let title = one_line(o.get("title").ok_or("title is required")?, "title", 300)?;
    if title.is_empty() {
        return Err("title is empty".into());
    }
    let text = match o.get("text") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => sanitize_untrusted(s.trim(), 8000),
        Some(_) => return Err("text must be a string".into()),
    };
    let url = match o.get("url") {
        None | Some(Value::Null) => None,
        Some(Value::String(u)) if u.len() <= 2000 && (u.starts_with("http://") || u.starts_with("https://")) && !u.chars().any(char::is_whitespace) => {
            Some(u.clone())
        }
        Some(_) => return Err("url must be an http(s) URL".into()),
    };
    let occurred_at = match o.get("occurredAt") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.as_i64().is_some_and(|x| x > 0) => n.as_i64(),
        Some(_) => return Err("occurredAt must be epoch milliseconds".into()),
    };
    let key = match o.get("key") {
        Some(k) => one_line(k, "key", 200)?,
        None => format!("{origin}-{}", &hex(&Sha256::digest(format!("{origin}|{title}").as_bytes()))[..10]),
    };
    let subject = match o.get("subject") {
        Some(s) => one_line(s, "subject", 200)?,
        None => origin.clone(),
    };
    let subject = if subject.is_empty() { origin.clone() } else { subject };
    Ok(Warn { origin, severity, title, key, subject, text, url, occurred_at })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_payload() {
        let w = parse_warn(&json!({"kind": "warn.phm.nginx.error", "key": "k1", "title": "nginx  down\n", "occurredAt": 5})).unwrap();
        assert_eq!((w.origin.as_str(), w.severity.as_str(), w.title.as_str(), w.subject.as_str()), ("phm.nginx", "error", "nginx down", "phm.nginx"));
        assert_eq!(w.occurred_at, Some(5));
        assert!(parse_warn(&json!({"kind": "warn.x"})).is_err());
        assert!(parse_warn(&json!({"origin": "X", "title": "t"})).is_err());
        assert!(parse_warn(&json!({"origin": "n8", "title": "t", "severity": "bad"})).is_err());
        assert!(parse_warn(&json!({"origin": "n8", "title": "t", "url": "ftp://x"})).is_err());
        assert_eq!(parse_warn(&json!({"origin": "n8", "title": "t"})).unwrap().severity, "warn");
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("-30m", 10_000_000), Some(10_000_000 - 1_800_000));
        assert_eq!(parse_time("now", 5), Some(5));
        assert_eq!(parse_time("1234", 5), Some(1234));
        assert_eq!(parse_time("-3x", 5), None);
    }

    #[test]
    fn keys() {
        let q: HashMap<String, String> =
            [("metric", "fs.used"), ("labels", "mount=/,dev=x")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(series_key(&q).unwrap(), "fs.used|dev=x|mount=/");
    }
}
