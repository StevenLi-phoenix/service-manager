//! Hub state behind one mutex: hub.db, the frame store, the alert engine and the in-memory
//! parts (node liveness, frame schemas, the group-commit frame buffer, pending secrets).
//! Everything here is synchronous; async callers lock, do a short piece of work, unlock.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::alert::{AlertConfig, AlertEngine};
use super::db;
use crate::collect::Series;
use crate::log;
use crate::model::event::{Event, Severity, sanitize_untrusted};
use crate::model::proto::{
    Command, CommandBody, CommandResult, Hello, HelloResp, PROTOCOL_VERSION, Push, PushResp, Snapshot,
};
use crate::model::spec::{NodeSpec, ServiceSpec};
use crate::store::{FrameStore, Tier};
use crate::util::{DEBUG, INFO, WARN};

pub const OFFLINE_AFTER_MS: i64 = 60_000;
pub const STALE_AFTER_MS: i64 = 30_000;
pub const CLOCK_SKEW_MS: i64 = 2_000;
pub const EVENTS_KEEP_MS: i64 = 30 * 86_400_000;
pub const EVENTS_KEEP_ROWS: i64 = 200_000;
pub const RAW_KEEP_MS: i64 = 7 * 86_400_000;
pub const M5_KEEP_MS: i64 = 90 * 86_400_000;
pub const H1_KEEP_MS: i64 = 730 * 86_400_000;

/// How long the hub keeps events and each frame tier (`hub --keep …`). The defaults are the
/// architecture §7 values; small disks (openwrt's eMMC) pass shorter ones.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub events_ms: i64,
    pub event_rows: i64,
    pub raw_ms: i64,
    pub m5_ms: i64,
    pub h1_ms: i64,
}

impl Default for Retention {
    fn default() -> Retention {
        Retention { events_ms: EVENTS_KEEP_MS, event_rows: EVENTS_KEEP_ROWS, raw_ms: RAW_KEEP_MS, m5_ms: M5_KEEP_MS, h1_ms: H1_KEEP_MS }
    }
}
pub const IDEM_KEEP_MS: i64 = 86_400_000;
pub const COMMAND_TTL_MS: i64 = 5 * 60_000;
/// Declarations are revision-tagged and idempotent on the controller, so they may wait longer.
pub const APPLY_TTL_MS: i64 = 86_400_000;
const PRUNE_BATCH: usize = 5_000;
const MAX_EVENT_BYTES: usize = 64 * 1024;
const PENDING_FLUSH_FRAMES: usize = 5_000;

pub struct Config {
    pub listen: Vec<std::net::SocketAddr>,
    pub data: PathBuf,
    pub sinks: Vec<String>,
    pub rules: Option<PathBuf>,
    /// Group-commit interval for frames.
    pub flush_ms: i64,
    pub keep: Retention,
}

/// Shared between all tasks and handlers.
pub struct Hub {
    inner: Mutex<Inner>,
    /// New events stored (long-poll and SSE waiters).
    pub events_tick: Notify,
    /// New commands queued (controller long-polls).
    pub commands_tick: Notify,
    /// Command results stored (operate requests waiting for them).
    pub results_tick: Notify,
}

impl Hub {
    pub fn open(cfg: &Config) -> rusqlite::Result<Hub> {
        let mut inner = Inner::open(&cfg.data, cfg.rules.clone())?;
        inner.keep = cfg.keep;
        Ok(Hub {
            inner: Mutex::new(inner),
            events_tick: Notify::new(),
            commands_tick: Notify::new(),
            results_tick: Notify::new(),
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone)]
pub struct NodeRt {
    pub state: String,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub last_frame_ms: Option<i64>,
    pub hello: Option<Value>,
    pub hello_ms: Option<i64>,
    pub clock_skew_ms: Option<i64>,
    pub last_schema: Option<u64>,
    pub snapshot: Option<Snapshot>,
    pub snapshot_ms: Option<i64>,
    pub last_batch: Option<u64>,
    dirty: bool,
}

impl NodeRt {
    fn new(now: i64) -> NodeRt {
        NodeRt {
            state: "unknown".into(),
            first_seen_ms: now,
            last_seen_ms: now,
            last_frame_ms: None,
            hello: None,
            hello_ms: None,
            clock_skew_ms: None,
            last_schema: None,
            snapshot: None,
            snapshot_ms: None,
            last_batch: None,
            dirty: true,
        }
    }

    pub fn stale(&self, now: i64) -> bool {
        self.last_frame_ms.is_none_or(|t| now - t > STALE_AFTER_MS)
    }

    pub fn summary(&self, name: &str, now: i64) -> Value {
        let h = self.hello.clone().unwrap_or(Value::Null);
        json!({
            "name": name,
            "state": self.state,
            "fresh": !self.stale(now),
            "last_seen_ms": self.last_seen_ms,
            "last_frame_ms": self.last_frame_ms,
            "first_seen_ms": self.first_seen_ms,
            "controller_version": h.get("controller_version"),
            "protocol": h.get("protocol"),
            "platform": h.get("platform"),
            "boot_time": h.get("boot_time"),
            "clock_skew_ms": self.clock_skew_ms,
            "hello_ms": self.hello_ms,
            "last_batch": self.last_batch,
        })
    }
}

pub struct SchemaInfo {
    pub sid: i64,
    pub columns: Vec<Series>,
    pub keys: Vec<String>,
}

struct PendingFrame {
    node_id: i64,
    ts: i64,
    schema: Arc<SchemaInfo>,
    values: Vec<f32>,
}

pub struct Inner {
    pub db: Connection,
    pub frames: FrameStore,
    pub alerts: AlertEngine,
    pub nodes: BTreeMap<String, NodeRt>,
    schemas: HashMap<(String, u64), Arc<SchemaInfo>>,
    node_ids: HashMap<String, i64>,
    resumed: HashSet<i64>,
    pending: Vec<PendingFrame>,
    pending_keys: HashSet<(i64, i64)>,
    max_ts: HashMap<i64, i64>,
    pub seq_head: i64,
    pub pruned_through: i64,
    pub keep: Retention,
    /// SecretSet bodies live only in memory (the commands table holds a redacted copy).
    secrets: HashMap<i64, CommandBody>,
    pub last_flush_ms: i64,
}

fn hub_event(ty: &str, component: &str, sev: Severity) -> Event {
    Event::new(ty, &format!("/service-manager/hub/{component}"), sev)
}

impl Inner {
    fn open(data: &Path, rules: Option<PathBuf>) -> rusqlite::Result<Inner> {
        let db = db::open(&data.join("hub.db"))?;
        let frames = FrameStore::open(&data.join("frames.db"))?;
        frames.conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let alerts = AlertEngine::open(&db, &AlertConfig { rules_path: rules })?;
        let max_seq: i64 = db.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
        let seq_head = db::meta_get(&db, "seq_head")?.max(max_seq);
        let pruned_through = db::meta_get(&db, "pruned_through")?;
        // Requests that were running when the hub stopped are retried by their clients.
        db.execute("DELETE FROM idempotency WHERE status IS NULL", [])?;
        let now = crate::util::now_ms();
        let mut nodes = BTreeMap::new();
        {
            let mut st = db.prepare(
                "SELECT name, state, first_seen_ms, last_seen_ms, last_frame_ms, hello, hello_ms, clock_skew_ms, last_schema, snapshot, snapshot_ms, last_batch FROM nodes",
            )?;
            let rows = st.query_map([], |r| {
                let hello: Option<String> = r.get(5)?;
                let snap: Option<String> = r.get(9)?;
                let state: String = r.get(1)?;
                let last_seen: i64 = r.get(3)?;
                Ok((
                    r.get::<_, String>(0)?,
                    NodeRt {
                        // Give online nodes a full offline window after a hub restart.
                        last_seen_ms: if state == "online" { last_seen.max(now) } else { last_seen },
                        state,
                        first_seen_ms: r.get(2)?,
                        last_frame_ms: r.get(4)?,
                        hello: hello.and_then(|h| serde_json::from_str(&h).ok()),
                        hello_ms: r.get(6)?,
                        clock_skew_ms: r.get(7)?,
                        last_schema: r.get::<_, Option<i64>>(8)?.map(|h| h as u64),
                        snapshot: snap.and_then(|s| serde_json::from_str(&s).ok()),
                        snapshot_ms: r.get(10)?,
                        last_batch: r.get::<_, Option<i64>>(11)?.map(|b| b as u64),
                        dirty: false,
                    },
                ))
            })?;
            for r in rows {
                let (n, rt) = r?;
                nodes.insert(n, rt);
            }
        }
        log!(INFO, "hub", "opened {} (seq head {seq_head}, {} nodes)", data.display(), nodes.len());
        Ok(Inner {
            db,
            frames,
            alerts,
            nodes,
            schemas: HashMap::new(),
            node_ids: HashMap::new(),
            resumed: HashSet::new(),
            pending: Vec::new(),
            pending_keys: HashSet::new(),
            max_ts: HashMap::new(),
            seq_head,
            pruned_through,
            keep: Retention::default(),
            secrets: HashMap::new(),
            last_flush_ms: now,
        })
    }

    // ---- events ----

    /// Stores events that are new (by id), assigns `seq`, feeds the alert engine and stores
    /// what it derives. Returns how many events were stored. Committed before returning.
    pub fn store_events(&mut self, evs: Vec<Event>) -> rusqlite::Result<usize> {
        let mut queue: VecDeque<Event> = evs.into();
        let mut stored = 0;
        let mut rounds = 0;
        while !queue.is_empty() {
            rounds += 1;
            if rounds > 8 {
                log!(WARN, "hub", "alert feedback did not settle; dropping {} derived events", queue.len());
                break;
            }
            let batch: Vec<Event> = queue.drain(..).collect();
            let head0 = self.seq_head;
            let res = (|| -> rusqlite::Result<Vec<Event>> {
                let tx = self.db.unchecked_transaction()?;
                let mut new = Vec::new();
                for mut ev in batch {
                    if db::event_exists(&tx, &ev.id)? {
                        continue;
                    }
                    self.seq_head += 1;
                    ev.seq = Some(self.seq_head);
                    db::event_insert(&tx, &ev)?;
                    new.push(ev);
                }
                if !new.is_empty() {
                    db::meta_set(&tx, "seq_head", self.seq_head)?;
                }
                tx.commit()?;
                Ok(new)
            })();
            let new = match res {
                Ok(n) => n,
                Err(e) => {
                    self.seq_head = head0;
                    return Err(e);
                }
            };
            stored += new.len();
            for ev in &new {
                log!(DEBUG, "hub", "event {} seq={} {}", ev.ty, ev.seq.unwrap_or(0), ev.node.as_deref().unwrap_or("-"));
                queue.extend(self.alerts.on_event(&self.db, ev));
            }
        }
        Ok(stored)
    }

    // ---- controller protocol ----

    fn node_online(&mut self, name: &str, now: i64, out: &mut Vec<Event>) {
        let rt = self.nodes.entry(name.to_string()).or_insert_with(|| NodeRt::new(now));
        let was = std::mem::replace(&mut rt.state, "online".into());
        let gap = now - rt.last_seen_ms;
        rt.last_seen_ms = now;
        rt.dirty = true;
        if was != "online" {
            log!(INFO, "hub", "node {name} online (was {was})");
            let mut data = json!({ "previous": was });
            if was == "offline" {
                data["offline_for_ms"] = json!(gap);
            }
            out.push(hub_event("node.online", "nodes", Severity::Info).node(name).data(data));
            self.persist_node(name);
        }
    }

    fn persist_node(&mut self, name: &str) {
        let Some(rt) = self.nodes.get_mut(name) else { return };
        let r = self.db.execute(
            "INSERT INTO nodes(name, state, first_seen_ms, last_seen_ms, last_frame_ms, hello, hello_ms, clock_skew_ms, last_schema, snapshot, snapshot_ms, last_batch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(name) DO UPDATE SET state = excluded.state, last_seen_ms = excluded.last_seen_ms,
               last_frame_ms = excluded.last_frame_ms, hello = excluded.hello, hello_ms = excluded.hello_ms,
               clock_skew_ms = excluded.clock_skew_ms, last_schema = excluded.last_schema, snapshot = excluded.snapshot,
               snapshot_ms = excluded.snapshot_ms, last_batch = excluded.last_batch",
            rusqlite::params![
                name,
                rt.state,
                rt.first_seen_ms,
                rt.last_seen_ms,
                rt.last_frame_ms,
                rt.hello.as_ref().map(|h| h.to_string()),
                rt.hello_ms,
                rt.clock_skew_ms,
                rt.last_schema.map(|h| h as i64),
                rt.snapshot.as_ref().and_then(|s| serde_json::to_string(s).ok()),
                rt.snapshot_ms,
                rt.last_batch.map(|b| b as i64),
            ],
        );
        match r {
            Ok(_) => rt.dirty = false,
            Err(e) => log!(WARN, "hub", "persist node {name}: {e}"),
        }
    }

    pub fn hello(&mut self, h: Hello, now: i64) -> rusqlite::Result<(HelloResp, usize)> {
        let mut out = Vec::new();
        if h.protocol != PROTOCOL_VERSION {
            let reason = format!("protocol {} not supported (hub speaks {PROTOCOL_VERSION})", h.protocol);
            log!(WARN, "hub", "hello from {} rejected: {reason}", h.node);
            out.push(hub_event("node.protocol_mismatch", "nodes", Severity::Warning).node(&h.node).data(json!({
                "protocol": h.protocol, "expected": PROTOCOL_VERSION,
                "controller_version": sanitize_untrusted(&h.controller_version, 64),
            })));
            let n = self.store_events(out)?;
            return Ok((HelloResp { accepted: false, reason: Some(reason), hub_time_ms: now, spec_revision: 0 }, n));
        }
        let skew = h.clock_ms - now;
        let prev_boot = self.nodes.get(&h.node).and_then(|rt| rt.hello.as_ref()?.get("boot_time")?.as_u64());
        if let Some(prev) = prev_boot.filter(|p| *p != h.boot_time) {
            out.push(hub_event("node.rebooted", "nodes", Severity::Info).node(&h.node).data(json!({
                "boot_time": h.boot_time, "previous_boot_time": prev,
            })));
        }
        if skew.abs() > CLOCK_SKEW_MS {
            log!(WARN, "hub", "node {} clock skew {skew} ms", h.node);
            out.push(hub_event("node.clock_skew", "nodes", Severity::Warning).node(&h.node).data(json!({ "skew_ms": skew })));
        }
        self.node_online(&h.node, now, &mut out);
        let rt = self.nodes.get_mut(&h.node).expect("inserted by node_online");
        let mut hv = serde_json::to_value(&h).unwrap_or(Value::Null);
        if let Some(o) = hv.as_object_mut() {
            o.remove("clock_ms");
        }
        rt.hello = Some(hv);
        rt.hello_ms = Some(now);
        rt.clock_skew_ms = Some(skew);
        rt.last_schema = None;
        self.persist_node(&h.node);
        let spec_revision = db::spec_node_revision(&self.db, &h.node)?;
        log!(INFO, "hub", "hello from {} (controller {}, {} {}, spec rev {spec_revision})", h.node, h.controller_version, h.platform.os, h.platform.arch);
        let n = self.store_events(out)?;
        Ok((HelloResp { accepted: true, reason: None, hub_time_ms: now, spec_revision }, n))
    }

    fn frame_node_id(&mut self, node: &str) -> rusqlite::Result<i64> {
        if let Some(id) = self.node_ids.get(node) {
            return Ok(*id);
        }
        let id = self.frames.node_id(node)?;
        self.node_ids.insert(node.to_string(), id);
        Ok(id)
    }

    fn schema(&mut self, node: &str, node_id: i64, hash: u64, columns: Option<&Vec<Series>>) -> rusqlite::Result<Option<Arc<SchemaInfo>>> {
        let key = (node.to_string(), hash);
        if let Some(s) = self.schemas.get(&key) {
            return Ok(Some(s.clone()));
        }
        let cols: Vec<Series> = match columns {
            Some(c) => {
                self.db.execute(
                    "INSERT OR REPLACE INTO frame_columns(node, hash, columns) VALUES (?1, ?2, ?3)",
                    rusqlite::params![node, hash as i64, serde_json::to_string(c).unwrap_or_default()],
                )?;
                c.clone()
            }
            None => {
                let stored: Option<String> = rusqlite::OptionalExtension::optional(self.db.query_row(
                    "SELECT columns FROM frame_columns WHERE node = ?1 AND hash = ?2",
                    rusqlite::params![node, hash as i64],
                    |r| r.get(0),
                ))?;
                match stored.and_then(|s| serde_json::from_str(&s).ok()) {
                    Some(c) => c,
                    None => return Ok(None),
                }
            }
        };
        let keys: Vec<String> = cols.iter().map(|c| c.key()).collect();
        let sid = self.frames.schema_id(node_id, hash, &keys)?;
        let info = Arc::new(SchemaInfo { sid, columns: cols, keys });
        self.schemas.insert(key, info.clone());
        Ok(Some(info))
    }

    /// Latest known column list of a node (for the catalog).
    pub fn latest_schema(&mut self, node: &str) -> rusqlite::Result<Option<Arc<SchemaInfo>>> {
        let Some(hash) = self.nodes.get(node).and_then(|n| n.last_schema) else { return Ok(None) };
        let nid = self.frame_node_id(node)?;
        self.schema(node, nid, hash, None)
    }

    fn is_dup_frame(&mut self, node_id: i64, ts: i64) -> rusqlite::Result<bool> {
        let max = match self.max_ts.get(&node_id) {
            Some(m) => *m,
            None => {
                let m = self.frames.latest_ts(node_id)?.unwrap_or(i64::MIN);
                self.max_ts.insert(node_id, m);
                m
            }
        };
        if ts > max {
            return Ok(false);
        }
        Ok(self.pending_keys.contains(&(node_id, ts)) || self.frames.has_raw(node_id, ts)?)
    }

    /// One controller batch. Events are committed before this returns; frames go to the
    /// group-commit buffer. Returns the response and how many events were stored.
    pub fn push(&mut self, p: Push, now: i64) -> rusqlite::Result<(PushResp, usize)> {
        let node = p.node.clone();
        let mut out = Vec::new();
        self.node_online(&node, now, &mut out);
        let node_id = self.frame_node_id(&node)?;
        let mut need: BTreeSet<u64> = BTreeSet::new();
        let (mut stored_frames, mut dups) = (0usize, 0usize);
        for f in &p.frames {
            let Some(schema) = self.schema(&node, node_id, f.schema_hash, f.columns.as_ref())? else {
                need.insert(f.schema_hash);
                continue;
            };
            if schema.keys.len() != f.values.len() {
                log!(WARN, "hub", "{node}: frame at {} has {} values for {} columns; dropped", f.ts_ms, f.values.len(), schema.keys.len());
                continue;
            }
            if self.is_dup_frame(node_id, f.ts_ms)? {
                dups += 1;
                continue;
            }
            let values: Vec<f32> = f.values.iter().map(|v| v.unwrap_or(f32::NAN)).collect();
            if !p.replay {
                out.extend(self.alerts.on_frame(&self.db, &node, f.ts_ms, &schema.columns, &values));
            }
            self.pending_keys.insert((node_id, f.ts_ms));
            let m = self.max_ts.entry(node_id).or_insert(i64::MIN);
            *m = (*m).max(f.ts_ms);
            self.pending.push(PendingFrame { node_id, ts: f.ts_ms, schema: schema.clone(), values });
            stored_frames += 1;
            let rt = self.nodes.get_mut(&node).expect("online");
            if !p.replay || rt.last_frame_ms.is_none_or(|t| t < f.ts_ms) {
                rt.last_frame_ms = Some(rt.last_frame_ms.unwrap_or(0).max(f.ts_ms));
            }
            if !p.replay {
                rt.last_schema = Some(f.schema_hash);
            }
        }
        let mut accepted = 0usize;
        for mut ev in p.events {
            ev.seq = None;
            match &ev.node {
                Some(n) if n != &node => {
                    log!(WARN, "hub", "{node}: event {} claims node {n}; dropped", ev.id);
                    continue;
                }
                None => ev.node = Some(node.clone()),
                _ => {}
            }
            if ev.id.is_empty() || ev.id.len() > 128 || ev.ty.is_empty() || ev.ty.len() > 128 {
                log!(WARN, "hub", "{node}: event with bad id/type dropped");
                continue;
            }
            if serde_json::to_vec(&ev).map(|v| v.len()).unwrap_or(usize::MAX) > MAX_EVENT_BYTES {
                log!(WARN, "hub", "{node}: event {} larger than {MAX_EVENT_BYTES} bytes dropped", ev.id);
                continue;
            }
            accepted += 1;
            out.push(ev);
        }
        let rt = self.nodes.get_mut(&node).expect("online");
        if let Some(s) = p.snapshot {
            rt.snapshot = Some(s);
            rt.snapshot_ms = Some(now);
        }
        rt.last_batch = Some(p.batch);
        rt.dirty = true;
        let n = self.store_events(out)?;
        let need_schema: Vec<u64> = need.into_iter().collect();
        // Not acked while frames are missing their schema: the controller resends the batch with
        // columns; frames and events already stored are deduplicated.
        let acked_batch = if need_schema.is_empty() { p.batch } else { p.batch.saturating_sub(1) };
        log!(
            DEBUG,
            "hub",
            "push {node} batch={} replay={} frames={stored_frames} dup={dups} events={accepted} stored={n} need_schema={}",
            p.batch,
            p.replay,
            need_schema.len()
        );
        Ok((PushResp { acked_batch, need_schema }, n))
    }

    pub fn flush_due(&self, now: i64, every_ms: i64) -> bool {
        !self.pending.is_empty() && (now - self.last_flush_ms >= every_ms || self.pending.len() >= PENDING_FLUSH_FRAMES)
    }

    /// Group commit: writes buffered frames in one transaction and persists node liveness.
    pub fn flush(&mut self) -> rusqlite::Result<usize> {
        self.last_flush_ms = crate::util::now_ms();
        let dirty_nodes: Vec<String> = self.nodes.iter().filter(|(_, r)| r.dirty).map(|(n, _)| n.clone()).collect();
        for n in dirty_nodes {
            self.persist_node(&n);
        }
        if self.pending.is_empty() {
            return Ok(0);
        }
        let t0 = std::time::Instant::now();
        let mut frames = std::mem::take(&mut self.pending);
        self.pending_keys.clear();
        frames.sort_by_key(|f| (f.node_id, f.ts));
        let n = frames.len();
        self.frames.conn.execute_batch("BEGIN")?;
        let res = (|| -> rusqlite::Result<()> {
            let mut rebuild: BTreeSet<(i64, u8, i64)> = BTreeSet::new();
            for f in &frames {
                if self.resumed.insert(f.node_id) {
                    self.frames.resume(f.node_id)?;
                }
                match self.frames.open_bucket(f.node_id, Tier::M5) {
                    Some(b) if f.ts < b => {
                        if self.frames.insert_raw(f.node_id, f.ts, f.schema.sid, &f.values)? {
                            for (i, tier) in [Tier::M5, Tier::H1].into_iter().enumerate() {
                                rebuild.insert((f.node_id, i as u8, f.ts - f.ts.rem_euclid(tier.width_ms())));
                            }
                        }
                    }
                    _ => self.frames.insert(f.node_id, f.ts, f.schema.sid, &f.values)?,
                }
            }
            for (nid, t, bucket) in rebuild {
                self.frames.rebuild_bucket(nid, if t == 0 { Tier::M5 } else { Tier::H1 }, bucket)?;
            }
            Ok(())
        })();
        match res.and_then(|_| self.frames.conn.execute_batch("COMMIT")) {
            Ok(()) => {
                log!(DEBUG, "hub", "flushed {n} frames in {} ms", t0.elapsed().as_millis());
                Ok(n)
            }
            Err(e) => {
                let _ = self.frames.conn.execute_batch("ROLLBACK");
                // Rollup accumulators may now be ahead of the rolled-back rows: rebuild them.
                self.resumed.clear();
                self.max_ts.clear();
                log!(WARN, "hub", "frame flush of {n} frames failed: {e}");
                Err(e)
            }
        }
    }

    /// Raw-tier points of `key` still in the group-commit buffer.
    pub fn pending_points(&self, node_id: i64, key: &str, from: i64, to: i64) -> Vec<(i64, Option<f32>)> {
        self.pending
            .iter()
            .filter(|f| f.node_id == node_id && f.ts >= from && f.ts < to)
            .map(|f| (f.ts, f.schema.keys.iter().position(|k| k == key).and_then(|i| f.values.get(i).copied()).filter(|v| !v.is_nan())))
            .collect()
    }

    pub fn node_id_if_known(&mut self, node: &str) -> rusqlite::Result<i64> {
        self.frame_node_id(node)
    }

    // ---- periodic ----

    /// Every 5 s: node liveness, alert engine tick, command expiry. Returns events stored.
    pub fn tick(&mut self, now: i64) -> rusqlite::Result<(usize, bool)> {
        let mut out = Vec::new();
        let gone: Vec<String> = self
            .nodes
            .iter()
            .filter(|(_, r)| r.state == "online" && now - r.last_seen_ms > OFFLINE_AFTER_MS)
            .map(|(n, _)| n.clone())
            .collect();
        for n in gone {
            let rt = self.nodes.get_mut(&n).expect("listed");
            rt.state = "offline".into();
            log!(WARN, "hub", "node {n} offline (no push for {} s)", (now - rt.last_seen_ms) / 1000);
            out.push(hub_event("node.offline", "nodes", Severity::Error).node(&n).data(json!({
                "last_seen_ms": rt.last_seen_ms, "silent_for_ms": now - rt.last_seen_ms,
            })));
            self.persist_node(&n);
        }
        out.extend(self.alerts.tick(&self.db, now));
        let expired = db::commands_expired(&self.db, now)?;
        let any_expired = !expired.is_empty();
        for c in expired {
            let r = CommandResult { id: c.id, status: "expired".into(), message: Some("not answered before expiry".into()), output: Value::Null };
            self.record_result(&c, &r, now, &mut out)?;
        }
        Ok((self.store_events(out)?, any_expired))
    }

    /// One retention step (small batches). Returns true while more work remains.
    pub fn prune_step(&mut self, now: i64) -> rusqlite::Result<bool> {
        let mut more = false;
        let k = self.keep;
        let n = db::events_prune(&self.db, now - k.events_ms, k.event_rows, PRUNE_BATCH as i64)?;
        if n > 0 {
            let through = db::events_min_seq(&self.db)?.map(|m| m - 1).unwrap_or(self.seq_head);
            if through > self.pruned_through {
                self.pruned_through = through;
                db::meta_set(&self.db, "pruned_through", through)?;
            }
            more |= n == PRUNE_BATCH;
            log!(INFO, "hub", "retention: deleted {n} events (cursor floor {})", self.pruned_through);
        }
        for (tier, keep) in [(Tier::Raw, k.raw_ms), (Tier::M5, k.m5_ms), (Tier::H1, k.h1_ms)] {
            let n = self.frames.prune(tier, now - keep, PRUNE_BATCH)?;
            if n > 0 {
                log!(DEBUG, "hub", "retention: deleted {n} rows from {}", tier.table());
            }
            more |= n == PRUNE_BATCH;
        }
        Ok(more)
    }

    pub fn prune_misc(&mut self, now: i64) -> rusqlite::Result<()> {
        let a = db::idem_prune(&self.db, now - IDEM_KEEP_MS)?;
        let b = db::commands_prune(&self.db, now - 7 * 86_400_000)?;
        if a + b > 0 {
            log!(INFO, "hub", "retention: deleted {a} idempotency records, {b} old commands");
        }
        Ok(())
    }

    // ---- commands ----

    pub fn enqueue(&mut self, node: &str, body: CommandBody, operation: Option<&str>, by: &str, ttl_ms: i64, now: i64) -> rusqlite::Result<i64> {
        let mut v = serde_json::to_value(&body).unwrap_or(Value::Null);
        let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("?").to_string();
        let secret = matches!(body, CommandBody::SecretSet { .. });
        if secret && let Some(o) = v.as_object_mut() {
            o.insert("value_b64".into(), json!("[redacted]"));
        }
        let id = db::command_insert(&self.db, node, &kind, &v, operation, Some(by), now, now + ttl_ms)?;
        if secret {
            self.secrets.insert(id, body);
        }
        log!(INFO, "hub", "command {id} {kind} → {node} (by {by}, op {})", operation.unwrap_or("-"));
        Ok(id)
    }

    /// Unanswered commands for an controller long-poll; marks them delivered.
    pub fn commands_for(&mut self, node: &str, after: i64, now: i64) -> rusqlite::Result<Vec<Command>> {
        let rows = db::commands_pending(&self.db, node, after, now)?;
        let mut out = Vec::new();
        let mut lost = Vec::new();
        for r in rows {
            let body = if r.kind == "secret_set" {
                match self.secrets.get(&r.id) {
                    Some(b) => b.clone(),
                    None => {
                        lost.push(r);
                        continue;
                    }
                }
            } else {
                match serde_json::from_value::<CommandBody>(r.body.clone()) {
                    Ok(b) => b,
                    Err(e) => {
                        log!(WARN, "hub", "command {} unreadable: {e}", r.id);
                        continue;
                    }
                }
            };
            out.push(Command { id: r.id, expires_at_ms: r.expires_ms, operation: r.operation.clone(), body });
        }
        let mut evs = Vec::new();
        for r in lost {
            // The value was only in memory and the hub restarted since: the caller must resend.
            let res = CommandResult { id: r.id, status: "expired".into(), message: Some("secret value lost in a hub restart; set it again".into()), output: Value::Null };
            self.record_result(&r, &res, now, &mut evs)?;
        }
        if !evs.is_empty() {
            self.store_events(evs)?;
        }
        let ids: Vec<i64> = out.iter().map(|c| c.id).collect();
        db::commands_mark_delivered(&self.db, &ids, now)?;
        Ok(out)
    }

    fn record_result(&mut self, row: &db::CommandRow, r: &CommandResult, now: i64, out: &mut Vec<Event>) -> rusqlite::Result<bool> {
        let state = if r.status == "expired" { "expired" } else { "done" };
        let v = serde_json::to_value(r).unwrap_or(Value::Null);
        let stored = db::command_set_result(&self.db, row.id, &v, state, now)?;
        self.secrets.remove(&row.id);
        if stored && !matches!(row.kind.as_str(), "logs" | "processes") {
            let (ty, sev) = match r.status.as_str() {
                "ok" => ("operation.completed", Severity::Info),
                "rejected" => ("operation.rejected", Severity::Warning),
                "expired" => ("operation.expired", Severity::Warning),
                _ => ("operation.completed", Severity::Error),
            };
            let mut ev = hub_event(ty, "operations", sev).node(&row.node).data(json!({
                "command_id": row.id, "kind": row.kind, "status": r.status,
                "untrusted": { "message": r.message.as_deref().map(|m| sanitize_untrusted(m, 2048)) },
            }));
            if let Some(s) = command_service(&row.body) {
                ev = ev.service(&s);
            }
            if let Some(op) = &row.operation {
                ev = ev.correlation(op);
            }
            out.push(ev);
        }
        Ok(stored)
    }

    /// An controller's result. Err = (http status, message).
    pub fn result(&mut self, nodes: &[String], r: CommandResult, now: i64) -> Result<bool, (u16, String)> {
        let row = db::command_get(&self.db, r.id).map_err(|e| (500, e.to_string()))?.ok_or((404, format!("no command {}", r.id)))?;
        if !nodes.contains(&row.node) {
            return Err((403, format!("command {} belongs to another node", r.id)));
        }
        let node = row.node.clone();
        let mut evs = Vec::new();
        let stored = self.record_result(&row, &r, now, &mut evs).map_err(|e| (500, e.to_string()))?;
        if stored {
            log!(INFO, "hub", "command {} {} on {node}: {}", r.id, row.kind, r.status);
        }
        self.store_events(evs).map_err(|e| (500, e.to_string()))?;
        Ok(stored)
    }

    pub fn audit_requested(&mut self, node: &str, kind: &str, service: Option<&str>, cmd: i64, op: &str, by: &str) -> rusqlite::Result<usize> {
        let mut ev = hub_event("operation.requested", "operations", Severity::Info)
            .node(node)
            .correlation(op)
            .data(json!({ "command_id": cmd, "kind": kind, "by": by }));
        if let Some(s) = service {
            ev = ev.service(s);
        }
        self.store_events(vec![ev])
    }

    /// The node a service runs on: its declaration, else the node whose snapshot reports it.
    pub fn service_node(&self, id: &str) -> rusqlite::Result<Option<String>> {
        if let Some(s) = db::spec_latest(&self.db, "service", id)?
            && !s.deleted
        {
            return Ok(Some(s.node));
        }
        Ok(self
            .nodes
            .iter()
            .find(|(_, rt)| rt.snapshot.as_ref().is_some_and(|s| s.services.iter().any(|x| x.id == id)))
            .map(|(n, _)| n.clone()))
    }

    // ---- declarations ----

    /// `POST /v1/apply`. Returns (changed, response body, command ids).
    pub fn apply(&mut self, decl: Decl, dry_run: bool, by: &str, op: &str, now: i64) -> rusqlite::Result<Value> {
        let (kind, id, node, body) = match &decl {
            Decl::Service(s) => ("service", s.id.clone(), s.node.clone(), serde_json::to_value(s).unwrap_or(Value::Null)),
            Decl::Node(n) => ("node", n.node.clone(), n.node.clone(), serde_json::to_value(n).unwrap_or(Value::Null)),
        };
        let latest = db::spec_latest(&self.db, kind, &id)?;
        let prev = latest.as_ref().filter(|l| !l.deleted);
        let prev_body = prev.and_then(|p| p.body.clone()).unwrap_or(Value::Null);
        let mut diff = Vec::new();
        json_diff("", &prev_body, &body, &mut diff);
        let changed = prev.is_none() || !diff.is_empty();
        let moved_from = prev.filter(|p| p.node != node).map(|p| p.node.clone());
        let mut resp = json!({
            "kind": kind, "id": id, "node": node, "dry_run": dry_run, "changed": changed,
            "current_revision": latest.as_ref().map(|l| l.revision), "created": prev.is_none(),
            "moved_from": moved_from, "diff": diff,
        });
        if dry_run || !changed {
            resp["revision"] = json!(latest.as_ref().map(|l| l.revision));
            return Ok(resp);
        }
        let rev = db::spec_max_revision(&self.db)? + 1;
        let tx = self.db.unchecked_transaction()?;
        db::spec_insert(&tx, &db::SpecRow {
            kind: kind.into(),
            id: id.clone(),
            revision: rev,
            node: node.clone(),
            body: Some(body),
            deleted: false,
            applied_at: now,
            applied_by: Some(by.into()),
        })?;
        tx.commit()?;
        let mut cmds = Vec::new();
        if let Some(old) = &moved_from {
            cmds.push(self.enqueue(old, CommandBody::RemoveService { id: id.clone() }, Some(op), by, APPLY_TTL_MS, now)?);
        }
        let body = match decl {
            Decl::Service(spec) => CommandBody::ApplyService { spec: *spec, revision: rev },
            Decl::Node(spec) => CommandBody::ApplyNode { spec, revision: rev },
        };
        cmds.push(self.enqueue(&node, body, Some(op), by, APPLY_TTL_MS, now)?);
        let (ty, svc) = match (kind, prev.is_none()) {
            ("service", true) => ("service.registered", Some(id.as_str())),
            ("service", false) => ("service.updated", Some(id.as_str())),
            _ => ("node.updated", None),
        };
        let mut ev = hub_event(ty, "specs", Severity::Info).node(&node).correlation(op).data(json!({
            "revision": rev, "by": by, "moved_from": moved_from, "changed_paths": diff.iter().map(|d| d["path"].clone()).collect::<Vec<_>>(),
        }));
        if let Some(s) = svc {
            ev = ev.service(s);
        }
        self.store_events(vec![ev])?;
        log!(INFO, "hub", "applied {kind} {id} rev {rev} → {node} (by {by})");
        resp["revision"] = json!(rev);
        resp["command_ids"] = json!(cmds);
        Ok(resp)
    }

    /// `DELETE /v1/services/<id>`: tombstone revision + RemoveService. None = not declared.
    pub fn remove_service(&mut self, id: &str, by: &str, op: &str, now: i64) -> rusqlite::Result<Option<Value>> {
        let Some(latest) = db::spec_latest(&self.db, "service", id)?.filter(|l| !l.deleted) else { return Ok(None) };
        let rev = db::spec_max_revision(&self.db)? + 1;
        db::spec_insert(&self.db, &db::SpecRow {
            kind: "service".into(),
            id: id.into(),
            revision: rev,
            node: latest.node.clone(),
            body: None,
            deleted: true,
            applied_at: now,
            applied_by: Some(by.into()),
        })?;
        let cmd = self.enqueue(&latest.node, CommandBody::RemoveService { id: id.into() }, Some(op), by, APPLY_TTL_MS, now)?;
        let ev = hub_event("service.unregistered", "specs", Severity::Info)
            .node(&latest.node)
            .service(id)
            .correlation(op)
            .data(json!({ "revision": rev, "by": by }));
        self.store_events(vec![ev])?;
        log!(INFO, "hub", "removed service {id} rev {rev} from {} (by {by})", latest.node);
        Ok(Some(json!({ "id": id, "node": latest.node, "revision": rev, "command_ids": [cmd] })))
    }
}

pub enum Decl {
    Service(Box<ServiceSpec>),
    Node(NodeSpec),
}

fn command_service(body: &Value) -> Option<String> {
    body.get("id").and_then(|v| v.as_str()).map(String::from).or_else(|| {
        body.get("spec").and_then(|s| s.get("id")).and_then(|v| v.as_str()).map(String::from)
    })
}

/// Changed leaf paths between two JSON values (`{"path", "from", "to"}`).
pub fn json_diff(path: &str, a: &Value, b: &Value, out: &mut Vec<Value>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for k in keys {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                json_diff(&p, x.get(k).unwrap_or(&Value::Null), y.get(k).unwrap_or(&Value::Null), out);
            }
        }
        _ if a != b => out.push(json!({ "path": if path.is_empty() { "." } else { path }, "from": a, "to": b })),
        _ => {}
    }
}

/// Untrusted JSON made safe to store: strings sanitized and truncated, depth and size capped.
pub fn sanitize_json(v: &Value, depth: usize) -> Value {
    if depth > 8 {
        return json!("…");
    }
    match v {
        Value::String(s) => json!(sanitize_untrusted(s, 4096)),
        Value::Array(a) => Value::Array(a.iter().take(100).map(|x| sanitize_json(x, depth + 1)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().take(100).map(|(k, x)| (sanitize_untrusted(k, 128), sanitize_json(x, depth + 1))).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_paths() {
        let mut d = Vec::new();
        json_diff("", &json!({"a": 1, "b": {"c": [1], "d": "x"}}), &json!({"a": 1, "b": {"c": [2], "e": true}}), &mut d);
        let paths: Vec<&str> = d.iter().map(|x| x["path"].as_str().unwrap()).collect();
        assert_eq!(paths, vec!["b.c", "b.d", "b.e"]);
        let mut d = Vec::new();
        json_diff("", &Value::Null, &json!(1), &mut d);
        assert_eq!(d[0]["path"], ".");
    }

    fn tmp_inner(name: &str) -> (Inner, PathBuf) {
        let d = std::env::temp_dir().join(format!("sm-hub-core-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        (Inner::open(&d, None).unwrap(), d)
    }

    fn hello(node: &str, clock: i64) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            node: node.into(),
            controller_version: "t".into(),
            platform: crate::model::proto::Platform { os: "linux".into(), os_version: "6".into(), arch: "x".into() },
            capabilities: vec![],
            boot_time: 1,
            clock_ms: clock,
        }
    }

    fn types(i: &Inner) -> Vec<String> {
        db::events_query(&i.db, &db::EventFilter { after: Some(0), limit: 100, ..Default::default() })
            .unwrap()
            .into_iter()
            .map(|(_, j)| serde_json::from_str::<Value>(&j).unwrap()["type"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn offline_after_60s_and_back() {
        let (mut i, d) = tmp_inner("offline");
        let t = crate::util::now_ms();
        i.hello(hello("n1", t), t).unwrap();
        assert_eq!(i.tick(t + OFFLINE_AFTER_MS).unwrap().0, 0);
        assert_eq!(i.tick(t + OFFLINE_AFTER_MS + 1).unwrap().0, 1);
        assert_eq!(i.nodes["n1"].state, "offline");
        assert_eq!(i.tick(t + 2 * OFFLINE_AFTER_MS).unwrap().0, 0, "offline is reported once");
        let p = Push { node: "n1".into(), batch: 1, frames: vec![], events: vec![], snapshot: None, replay: false };
        i.push(p, t + 3 * OFFLINE_AFTER_MS).unwrap();
        assert_eq!(types(&i), vec!["node.online", "node.offline", "node.online"]);
        // Clock skew and reboot on the next hello.
        let mut h = hello("n1", t + 3 * OFFLINE_AFTER_MS + 5_000);
        h.boot_time = 2;
        i.hello(h, t + 3 * OFFLINE_AFTER_MS).unwrap();
        assert_eq!(types(&i)[3..], ["node.rebooted", "node.clock_skew"]);
        drop(i);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn late_frames_rebuild_closed_rollups() {
        let (mut i, d) = tmp_inner("late");
        let cols = vec![crate::collect::Series { name: "x".into(), labels: vec![], unit: "1".into(), kind: crate::collect::Kind::Gauge }];
        let base = 1_800_000_000_000i64 - 1_800_000_000_000i64.rem_euclid(3_600_000);
        let wf = |ts: i64, v: f32, c: bool| crate::model::proto::WireFrame { ts_ms: ts, schema_hash: 1, columns: c.then(|| cols.clone()), values: vec![Some(v)] };
        let push = |frames, replay| Push { node: "n".into(), batch: 1, frames, events: vec![], snapshot: None, replay };
        // Live: bucket 0 gets 1.0 at +0 s and +20 s; bucket 1 (5 min) starts → bucket 0 is written.
        i.push(push(vec![wf(base, 1.0, true), wf(base + 20_000, 1.0, false), wf(base + 300_000, 5.0, false)], false), base).unwrap();
        i.flush().unwrap();
        let nid = i.node_id_if_known("n").unwrap();
        assert_eq!(i.frames.query(nid, "x", base, base + 1, Tier::M5).unwrap(), vec![(base, Some(1.0))]);
        // Replay: a frame for the closed bucket 0 arrives late; the bucket is recomputed.
        i.push(push(vec![wf(base + 10_000, 4.0, false)], true), base).unwrap();
        i.flush().unwrap();
        assert_eq!(i.frames.query(nid, "x", base, base + 1, Tier::M5).unwrap(), vec![(base, Some(2.0))]);
        // The open bucket keeps accumulating and is right when it closes.
        i.push(push(vec![wf(base + 310_000, 7.0, false), wf(base + 600_000, 0.0, false)], false), base).unwrap();
        i.flush().unwrap();
        assert_eq!(i.frames.query(nid, "x", base + 300_000, base + 300_001, Tier::M5).unwrap(), vec![(base + 300_000, Some(6.0))]);
        drop(i);
        // After a restart the open 5-minute bucket (600 000) is rebuilt from raw frames.
        let mut i = Inner::open(&d, None).unwrap();
        i.push(push(vec![wf(base + 610_000, 2.0, false), wf(base + 900_000, 0.0, false)], false), base).unwrap();
        i.flush().unwrap();
        let nid = i.node_id_if_known("n").unwrap();
        assert_eq!(i.frames.query(nid, "x", base + 600_000, base + 600_001, Tier::M5).unwrap(), vec![(base + 600_000, Some(1.0))]);
        drop(i);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn sanitize_nested() {
        let v = sanitize_json(&json!({"k\u{1b}": ["a\u{7}b", 1]}), 0);
        assert_eq!(v, json!({"k": ["ab", 1]}));
    }
}
