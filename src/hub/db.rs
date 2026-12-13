//! hub.db: schema and the small queries hub-core runs against it. Every function here is
//! synchronous and short; callers hold the hub mutex and keep transactions small.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::model::event::Event;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    seq      INTEGER PRIMARY KEY,
    id       TEXT UNIQUE NOT NULL,
    time_ms  INTEGER NOT NULL,
    type     TEXT NOT NULL,
    node     TEXT,
    service  TEXT,
    severity INTEGER NOT NULL,
    json     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_type    ON events(type, seq);
CREATE INDEX IF NOT EXISTS events_node    ON events(node, seq);
CREATE INDEX IF NOT EXISTS events_service ON events(service, seq);
CREATE INDEX IF NOT EXISTS events_time    ON events(time_ms);
-- seq_head: last assigned seq (survives retention); pruned_through: seqs <= this were deleted
CREATE TABLE IF NOT EXISTS hub_meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
-- kind = service | node; revision is global and strictly increasing; deleted = tombstone
CREATE TABLE IF NOT EXISTS specs (
    kind       TEXT NOT NULL,
    id         TEXT NOT NULL,
    revision   INTEGER NOT NULL,
    node       TEXT NOT NULL,
    body       TEXT,
    deleted    INTEGER NOT NULL DEFAULT 0,
    applied_at INTEGER NOT NULL,
    applied_by TEXT,
    PRIMARY KEY (kind, id, revision)
);
CREATE INDEX IF NOT EXISTS specs_node ON specs(node, revision);
-- hash = hex SHA-256 of the token; the token itself is never stored
CREATE TABLE IF NOT EXISTS tokens (
    hash       TEXT PRIMARY KEY,
    id         TEXT UNIQUE NOT NULL,
    name       TEXT NOT NULL,
    scopes     TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    expires_ms INTEGER,
    revoked_ms INTEGER
);
-- state: queued | delivered | done | expired. SecretSet bodies are stored redacted.
CREATE TABLE IF NOT EXISTS commands (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    node         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    body         TEXT NOT NULL,
    operation    TEXT,
    requested_by TEXT,
    created_ms   INTEGER NOT NULL,
    expires_ms   INTEGER NOT NULL,
    state        TEXT NOT NULL,
    delivered_ms INTEGER,
    result       TEXT,
    result_ms    INTEGER
);
CREATE INDEX IF NOT EXISTS commands_node ON commands(node, id);
-- status NULL = request still running
CREATE TABLE IF NOT EXISTS idempotency (
    key        TEXT NOT NULL,
    token      TEXT NOT NULL,
    request    TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    status     INTEGER,
    body       TEXT,
    command_id INTEGER,
    PRIMARY KEY (key, token)
);
CREATE TABLE IF NOT EXISTS nodes (
    name          TEXT PRIMARY KEY,
    state         TEXT NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    last_frame_ms INTEGER,
    hello         TEXT,
    hello_ms      INTEGER,
    clock_skew_ms INTEGER,
    last_schema   INTEGER,
    snapshot      TEXT,
    snapshot_ms   INTEGER,
    last_batch    INTEGER
);
-- full column descriptions (unit, kind) per frame schema, for the catalog and on_frame
CREATE TABLE IF NOT EXISTS frame_columns (
    node    TEXT NOT NULL,
    hash    INTEGER NOT NULL,
    columns TEXT NOT NULL,
    PRIMARY KEY (node, hash)
);
";

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-4096; PRAGMA mmap_size=0;",
    )?;
    c.execute_batch(SCHEMA)?;
    Ok(c)
}

pub fn meta_get(c: &Connection, key: &str) -> rusqlite::Result<i64> {
    Ok(c.query_row("SELECT value FROM hub_meta WHERE key = ?1", [key], |r| r.get(0)).optional()?.unwrap_or(0))
}

pub fn meta_set(c: &Connection, key: &str, v: i64) -> rusqlite::Result<()> {
    c.prepare_cached("INSERT INTO hub_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value")?
        .execute(params![key, v])?;
    Ok(())
}

pub fn event_exists(c: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(c.prepare_cached("SELECT 1 FROM events WHERE id = ?1")?.query_row([id], |_| Ok(())).optional()?.is_some())
}

/// Inserts an event whose `seq` is already set. The caller owns the transaction.
pub fn event_insert(c: &Connection, ev: &Event) -> rusqlite::Result<()> {
    let json = serde_json::to_string(ev).unwrap_or_default();
    let time_ms = ev.time_ms().unwrap_or_else(crate::util::now_ms);
    c.prepare_cached(
        "INSERT INTO events(seq, id, time_ms, type, node, service, severity, json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![ev.seq, ev.id, time_ms, ev.ty, ev.node, ev.service, ev.severity.as_i64(), json])?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub after: Option<i64>,
    /// `service.*` = prefix; `service` = exact or `service.` prefix.
    pub ty: Option<String>,
    pub node: Option<String>,
    pub service: Option<String>,
    pub min_severity: Option<i64>,
    pub limit: i64,
}

/// Matching events as (seq, json). With `after` set: ascending from the cursor; without:
/// the newest `limit` matches, still returned in ascending order.
pub fn events_query(c: &Connection, f: &EventFilter) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut sql = String::from("SELECT seq, json FROM events WHERE seq > ?1");
    let mut args: Vec<rusqlite::types::Value> = vec![f.after.unwrap_or(0).into()];
    if let Some(t) = &f.ty {
        if let Some(p) = t.strip_suffix('*') {
            args.push(p.to_string().into());
            args.push((p.len() as i64).into());
            sql.push_str(&format!(" AND substr(type, 1, ?{}) = ?{}", args.len(), args.len() - 1));
        } else {
            let dotted = format!("{t}.");
            args.push(t.clone().into());
            let i = args.len();
            args.push((dotted.len() as i64).into());
            args.push(dotted.into());
            sql.push_str(&format!(" AND (type = ?{i} OR substr(type, 1, ?{}) = ?{})", i + 1, i + 2));
        }
    }
    if let Some(n) = &f.node {
        args.push(n.clone().into());
        sql.push_str(&format!(" AND node = ?{}", args.len()));
    }
    if let Some(s) = &f.service {
        args.push(s.clone().into());
        sql.push_str(&format!(" AND service = ?{}", args.len()));
    }
    if let Some(m) = f.min_severity {
        args.push(m.into());
        sql.push_str(&format!(" AND severity >= ?{}", args.len()));
    }
    args.push(f.limit.into());
    let desc = f.after.is_none();
    sql.push_str(&format!(" ORDER BY seq {} LIMIT ?{}", if desc { "DESC" } else { "ASC" }, args.len()));
    let mut st = c.prepare_cached(&sql)?;
    let mut rows: Vec<(i64, String)> =
        st.query_map(rusqlite::params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    if desc {
        rows.reverse();
    }
    Ok(rows)
}

/// Deletes up to `limit` events that are older than `before_ms` or beyond the newest
/// `max_rows`. Returns the number deleted.
pub fn events_prune(c: &Connection, before_ms: i64, max_rows: i64, limit: i64) -> rusqlite::Result<usize> {
    let head: i64 = c.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
    c.execute(
        "DELETE FROM events WHERE seq IN (SELECT seq FROM events WHERE time_ms < ?1 OR seq <= ?2 ORDER BY seq LIMIT ?3)",
        params![before_ms, head - max_rows, limit],
    )
}

pub fn events_min_seq(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row("SELECT min(seq) FROM events", [], |r| r.get(0))
}

// ---- tokens ----

pub struct TokenRow {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_ms: i64,
    pub expires_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
}

fn token_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TokenRow> {
    let scopes: String = r.get(2)?;
    Ok(TokenRow {
        id: r.get(0)?,
        name: r.get(1)?,
        scopes: serde_json::from_str(&scopes).unwrap_or_default(),
        created_ms: r.get(3)?,
        expires_ms: r.get(4)?,
        revoked_ms: r.get(5)?,
    })
}

pub fn token_by_hash(c: &Connection, hash: &str) -> rusqlite::Result<Option<TokenRow>> {
    c.prepare_cached("SELECT id, name, scopes, created_ms, expires_ms, revoked_ms FROM tokens WHERE hash = ?1")?
        .query_row([hash], token_row)
        .optional()
}

pub fn token_insert(c: &Connection, hash: &str, row: &TokenRow) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO tokens(hash, id, name, scopes, created_ms, expires_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![hash, row.id, row.name, serde_json::to_string(&row.scopes).unwrap_or_default(), row.created_ms, row.expires_ms],
    )?;
    Ok(())
}

pub fn token_list(c: &Connection) -> rusqlite::Result<Vec<TokenRow>> {
    let mut st = c.prepare("SELECT id, name, scopes, created_ms, expires_ms, revoked_ms FROM tokens ORDER BY created_ms")?;
    st.query_map([], token_row)?.collect()
}

/// Revokes by id or name; returns how many tokens were revoked.
pub fn token_revoke(c: &Connection, id_or_name: &str, now: i64) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE tokens SET revoked_ms = ?2 WHERE (id = ?1 OR name = ?1) AND revoked_ms IS NULL",
        params![id_or_name, now],
    )
}

// ---- specs ----

#[derive(Debug, Clone)]
pub struct SpecRow {
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub node: String,
    pub body: Option<Value>,
    pub deleted: bool,
    pub applied_at: i64,
    pub applied_by: Option<String>,
}

impl SpecRow {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "kind": self.kind, "id": self.id, "revision": self.revision, "node": self.node,
            "deleted": self.deleted, "applied_at_ms": self.applied_at, "applied_by": self.applied_by,
            "spec": self.body,
        })
    }
}

fn spec_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SpecRow> {
    let body: Option<String> = r.get(4)?;
    Ok(SpecRow {
        kind: r.get(0)?,
        id: r.get(1)?,
        revision: r.get(2)?,
        node: r.get(3)?,
        body: body.and_then(|b| serde_json::from_str(&b).ok()),
        deleted: r.get::<_, i64>(5)? != 0,
        applied_at: r.get(6)?,
        applied_by: r.get(7)?,
    })
}

const SPEC_COLS: &str = "kind, id, revision, node, body, deleted, applied_at, applied_by";

pub fn spec_latest(c: &Connection, kind: &str, id: &str) -> rusqlite::Result<Option<SpecRow>> {
    c.prepare_cached(&format!("SELECT {SPEC_COLS} FROM specs WHERE kind = ?1 AND id = ?2 ORDER BY revision DESC LIMIT 1"))?
        .query_row([kind, id], spec_row)
        .optional()
}

/// Latest revision of every declaration (tombstones included).
pub fn specs_latest_all(c: &Connection) -> rusqlite::Result<Vec<SpecRow>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {SPEC_COLS} FROM specs s WHERE revision = (SELECT max(revision) FROM specs t WHERE t.kind = s.kind AND t.id = s.id) ORDER BY kind, id"
    ))?;
    st.query_map([], spec_row)?.collect()
}

pub fn spec_history(c: &Connection, kind: &str, id: &str) -> rusqlite::Result<Vec<SpecRow>> {
    let mut st = c.prepare_cached(&format!("SELECT {SPEC_COLS} FROM specs WHERE kind = ?1 AND id = ?2 ORDER BY revision"))?;
    st.query_map([kind, id], spec_row)?.collect()
}

pub fn spec_insert(c: &Connection, row: &SpecRow) -> rusqlite::Result<()> {
    c.execute(
        &format!("INSERT INTO specs({SPEC_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"),
        params![
            row.kind,
            row.id,
            row.revision,
            row.node,
            row.body.as_ref().map(|b| b.to_string()),
            row.deleted as i64,
            row.applied_at,
            row.applied_by
        ],
    )?;
    Ok(())
}

pub fn spec_max_revision(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("SELECT coalesce(max(revision), 0) FROM specs", [], |r| r.get(0))
}

/// Highest revision of anything that targets (or targeted) `node`.
pub fn spec_node_revision(c: &Connection, node: &str) -> rusqlite::Result<i64> {
    c.prepare_cached("SELECT coalesce(max(revision), 0) FROM specs WHERE node = ?1")?.query_row([node], |r| r.get(0))
}

// ---- commands ----

#[derive(Debug, Clone)]
pub struct CommandRow {
    pub id: i64,
    pub node: String,
    pub kind: String,
    pub body: Value,
    pub operation: Option<String>,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub state: String,
    pub result: Option<Value>,
}

fn command_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CommandRow> {
    let body: String = r.get(3)?;
    let result: Option<String> = r.get(8)?;
    Ok(CommandRow {
        id: r.get(0)?,
        node: r.get(1)?,
        kind: r.get(2)?,
        body: serde_json::from_str(&body).unwrap_or(Value::Null),
        operation: r.get(4)?,
        created_ms: r.get(5)?,
        expires_ms: r.get(6)?,
        state: r.get(7)?,
        result: result.and_then(|s| serde_json::from_str(&s).ok()),
    })
}

const CMD_COLS: &str = "id, node, kind, body, operation, created_ms, expires_ms, state, result";

#[allow(clippy::too_many_arguments)]
pub fn command_insert(
    c: &Connection,
    node: &str,
    kind: &str,
    body: &Value,
    operation: Option<&str>,
    by: Option<&str>,
    now: i64,
    expires: i64,
) -> rusqlite::Result<i64> {
    c.prepare_cached(
        "INSERT INTO commands(node, kind, body, operation, requested_by, created_ms, expires_ms, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued')",
    )?
    .execute(params![node, kind, body.to_string(), operation, by, now, expires])?;
    Ok(c.last_insert_rowid())
}

pub fn command_get(c: &Connection, id: i64) -> rusqlite::Result<Option<CommandRow>> {
    c.prepare_cached(&format!("SELECT {CMD_COLS} FROM commands WHERE id = ?1"))?.query_row([id], command_row).optional()
}

/// Queued or delivered (not yet answered), unexpired commands for `node` with id > after.
pub fn commands_pending(c: &Connection, node: &str, after: i64, now: i64) -> rusqlite::Result<Vec<CommandRow>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {CMD_COLS} FROM commands WHERE node = ?1 AND id > ?2 AND state IN ('queued', 'delivered') AND expires_ms > ?3 ORDER BY id LIMIT 100"
    ))?;
    st.query_map(params![node, after, now], command_row)?.collect()
}

pub fn commands_mark_delivered(c: &Connection, ids: &[i64], now: i64) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached("UPDATE commands SET state = 'delivered', delivered_ms = ?2 WHERE id = ?1 AND state = 'queued'")?;
    for id in ids {
        st.execute(params![id, now])?;
    }
    Ok(())
}

/// Stores a result once (later results for the same id are ignored). Returns true if stored.
pub fn command_set_result(c: &Connection, id: i64, result: &Value, state: &str, now: i64) -> rusqlite::Result<bool> {
    let n = c
        .prepare_cached("UPDATE commands SET state = ?3, result = ?2, result_ms = ?4 WHERE id = ?1 AND result IS NULL")?
        .execute(params![id, result.to_string(), state, now])?;
    Ok(n > 0)
}

/// Unanswered commands whose expiry passed (ids), for marking expired.
pub fn commands_expired(c: &Connection, now: i64) -> rusqlite::Result<Vec<CommandRow>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {CMD_COLS} FROM commands WHERE state IN ('queued', 'delivered') AND expires_ms <= ?1 LIMIT 500"
    ))?;
    st.query_map([now], command_row)?.collect()
}

pub fn commands_prune(c: &Connection, before_ms: i64) -> rusqlite::Result<usize> {
    c.execute("DELETE FROM commands WHERE state IN ('done', 'expired') AND created_ms < ?1", [before_ms])
}

// ---- idempotency ----

pub struct IdemRow {
    pub request: String,
    pub status: Option<u16>,
    pub body: Option<String>,
    pub command_id: Option<i64>,
}

pub fn idem_get(c: &Connection, key: &str, token: &str) -> rusqlite::Result<Option<IdemRow>> {
    c.prepare_cached("SELECT request, status, body, command_id FROM idempotency WHERE key = ?1 AND token = ?2")?
        .query_row([key, token], |r| {
            Ok(IdemRow { request: r.get(0)?, status: r.get::<_, Option<i64>>(1)?.map(|s| s as u16), body: r.get(2)?, command_id: r.get(3)? })
        })
        .optional()
}

pub fn idem_begin(c: &Connection, key: &str, token: &str, request: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO idempotency(key, token, request, created_ms) VALUES (?1, ?2, ?3, ?4)",
        params![key, token, request, now],
    )?;
    Ok(())
}

pub fn idem_finish(c: &Connection, key: &str, token: &str, status: u16, body: &str, cmd: Option<i64>) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE idempotency SET status = ?3, body = ?4, command_id = ?5 WHERE key = ?1 AND token = ?2",
        params![key, token, status as i64, body, cmd],
    )?;
    Ok(())
}

pub fn idem_abort(c: &Connection, key: &str, token: &str) -> rusqlite::Result<()> {
    c.execute("DELETE FROM idempotency WHERE key = ?1 AND token = ?2 AND status IS NULL", params![key, token])?;
    Ok(())
}

pub fn idem_prune(c: &Connection, before_ms: i64) -> rusqlite::Result<usize> {
    c.execute("DELETE FROM idempotency WHERE created_ms < ?1", [before_ms])
}
