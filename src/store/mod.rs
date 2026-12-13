//! Hub storage: one SQLite file (WAL). Metrics are stored as per-node "frames":
//! one row per node per sampling instant, holding every series of that node as a
//! little-endian f32 array (NaN = missing). See docs/architecture.md §7.1.
//!
//! Tiers: `frames_raw` (one f32 per column), `frames_5m` and `frames_1h` (avg, min, max
//! per column, so 3 f32). Rollups are accumulated in memory and written when a bucket
//! closes; retention deletes old rows in small batches.

pub mod sim;

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS nodes (
    node_id INTEGER PRIMARY KEY,
    name    TEXT NOT NULL UNIQUE
);
-- columns: JSON array of series keys (name|label=value...), in frame order
CREATE TABLE IF NOT EXISTS frame_schema (
    schema_id INTEGER PRIMARY KEY,
    node_id   INTEGER NOT NULL,
    hash      INTEGER NOT NULL,
    columns   TEXT NOT NULL,
    UNIQUE (node_id, hash)
);
CREATE TABLE IF NOT EXISTS frames_raw (node_id INTEGER, ts INTEGER, schema_id INTEGER, data BLOB, PRIMARY KEY (node_id, ts)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS frames_5m  (node_id INTEGER, ts INTEGER, schema_id INTEGER, data BLOB, PRIMARY KEY (node_id, ts)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS frames_1h  (node_id INTEGER, ts INTEGER, schema_id INTEGER, data BLOB, PRIMARY KEY (node_id, ts)) WITHOUT ROWID;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    Raw,
    M5,
    H1,
}

impl Tier {
    pub fn table(self) -> &'static str {
        match self {
            Tier::Raw => "frames_raw",
            Tier::M5 => "frames_5m",
            Tier::H1 => "frames_1h",
        }
    }
    /// Bucket width in milliseconds (0 for raw).
    pub fn width_ms(self) -> i64 {
        match self {
            Tier::Raw => 0,
            Tier::M5 => 300_000,
            Tier::H1 => 3_600_000,
        }
    }
    /// f32 values per column.
    pub fn stride(self) -> usize {
        if self == Tier::Raw { 1 } else { 3 }
    }
    /// Resolution picked for a query span (≤ 48 h raw, ≤ 30 d 5 min, else 1 h).
    pub fn for_span(span_ms: i64) -> Tier {
        if span_ms <= 48 * 3_600_000 {
            Tier::Raw
        } else if span_ms <= 30 * 86_400_000 {
            Tier::M5
        } else {
            Tier::H1
        }
    }
}

pub fn encode(values: &[f32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(values.len() * 4);
    for v in values {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

pub fn decode_at(blob: &[u8], idx: usize) -> Option<f32> {
    blob.get(idx * 4..idx * 4 + 4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Running avg/min/max of one node's frames for one rollup tier.
pub struct Acc {
    pub bucket: i64,
    pub schema_id: i64,
    n: Vec<u32>,
    sum: Vec<f64>,
    min: Vec<f32>,
    max: Vec<f32>,
}

impl Acc {
    fn new(bucket: i64, schema_id: i64, cols: usize) -> Acc {
        Acc { bucket, schema_id, n: vec![0; cols], sum: vec![0.0; cols], min: vec![f32::NAN; cols], max: vec![f32::NAN; cols] }
    }

    fn add(&mut self, v: &[f32]) {
        for (i, x) in v.iter().enumerate().take(self.n.len()) {
            if x.is_nan() {
                continue;
            }
            self.n[i] += 1;
            self.sum[i] += *x as f64;
            self.min[i] = if self.min[i].is_nan() { *x } else { self.min[i].min(*x) };
            self.max[i] = if self.max[i].is_nan() { *x } else { self.max[i].max(*x) };
        }
    }

    /// (avg, min, max) per column; a column with no samples is NaN in all three.
    pub fn values(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.n.len() * 3);
        for i in 0..self.n.len() {
            let avg = if self.n[i] > 0 { (self.sum[i] / self.n[i] as f64) as f32 } else { f32::NAN };
            out.extend_from_slice(&[avg, self.min[i], self.max[i]]);
        }
        out
    }
}

pub struct FrameStore {
    pub conn: Connection,
    schema_cols: HashMap<i64, Vec<String>>,
    schema_ids: HashMap<(i64, i64), i64>,
    acc: HashMap<(i64, Tier), Acc>,
}

impl FrameStore {
    pub fn open(path: &Path) -> rusqlite::Result<FrameStore> {
        let conn = Connection::open(path)?;
        // page_size only takes effect on a new file (before WAL). 8 KiB keeps rollup rows
        // (12 B × columns) inline instead of spilling into overflow pages.
        let page_size: i64 = std::env::var("SERVICE_MANAGER_PAGE_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(8192);
        conn.execute_batch(&format!("PRAGMA page_size={page_size};"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-8192; PRAGMA mmap_size=0; PRAGMA foreign_keys=ON;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Ok(FrameStore { conn, schema_cols: HashMap::new(), schema_ids: HashMap::new(), acc: HashMap::new() })
    }

    pub fn node_id(&self, name: &str) -> rusqlite::Result<i64> {
        self.conn.execute("INSERT OR IGNORE INTO nodes(name) VALUES (?1)", [name])?;
        self.conn.query_row("SELECT node_id FROM nodes WHERE name = ?1", [name], |r| r.get(0))
    }

    /// Registers (or finds) the column list of a node's frames.
    pub fn schema_id(&mut self, node_id: i64, hash: u64, columns: &[String]) -> rusqlite::Result<i64> {
        let h = hash as i64;
        if let Some(id) = self.schema_ids.get(&(node_id, h)) {
            return Ok(*id);
        }
        let cols = serde_json::to_string(columns).unwrap_or_default();
        self.conn.execute(
            "INSERT OR IGNORE INTO frame_schema(node_id, hash, columns) VALUES (?1, ?2, ?3)",
            params![node_id, h, cols],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT schema_id FROM frame_schema WHERE node_id = ?1 AND hash = ?2",
            params![node_id, h],
            |r| r.get(0),
        )?;
        self.schema_ids.insert((node_id, h), id);
        self.schema_cols.insert(id, columns.to_vec());
        Ok(id)
    }

    fn columns(&mut self, schema_id: i64) -> rusqlite::Result<&Vec<String>> {
        if !self.schema_cols.contains_key(&schema_id) {
            let text: String =
                self.conn.query_row("SELECT columns FROM frame_schema WHERE schema_id = ?1", [schema_id], |r| r.get(0))?;
            let cols: Vec<String> = serde_json::from_str(&text).unwrap_or_default();
            self.schema_cols.insert(schema_id, cols);
        }
        Ok(&self.schema_cols[&schema_id])
    }

    /// Appends one raw frame and feeds the rollups; a closed bucket is written out.
    /// The caller owns the transaction.
    pub fn insert(&mut self, node_id: i64, ts: i64, schema_id: i64, values: &[f32]) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO frames_raw(node_id, ts, schema_id, data) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![node_id, ts, schema_id, encode(values)])?;
        for tier in [Tier::M5, Tier::H1] {
            let bucket = ts - ts.rem_euclid(tier.width_ms());
            let key = (node_id, tier);
            let flush = match self.acc.get(&key) {
                Some(a) => a.bucket != bucket || a.schema_id != schema_id,
                None => false,
            };
            if flush {
                let a = self.acc.remove(&key).expect("checked");
                self.write_rollup(node_id, tier, &a)?;
            }
            self.acc.entry(key).or_insert_with(|| Acc::new(bucket, schema_id, values.len())).add(values);
        }
        Ok(())
    }

    /// Raw insert that leaves the in-memory rollups alone (a late or replayed frame whose bucket
    /// is already closed); follow with `rebuild_bucket`. Returns whether a row was added.
    pub fn insert_raw(&self, node_id: i64, ts: i64, schema_id: i64, values: &[f32]) -> rusqlite::Result<bool> {
        let n = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO frames_raw(node_id, ts, schema_id, data) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![node_id, ts, schema_id, encode(values)])?;
        Ok(n > 0)
    }

    /// Start of the bucket the in-memory accumulator of `tier` is collecting for this node.
    pub fn open_bucket(&self, node_id: i64, tier: Tier) -> Option<i64> {
        self.acc.get(&(node_id, tier)).map(|a| a.bucket)
    }

    pub fn has_raw(&self, node_id: i64, ts: i64) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached("SELECT 1 FROM frames_raw WHERE node_id = ?1 AND ts = ?2")?
            .query_row(params![node_id, ts], |_| Ok(()))
            .optional()
            .map(|o| o.is_some())
    }

    /// Recomputes one rollup bucket from raw frames (only frames with the bucket's last schema
    /// count, as on the live path). The open bucket replaces the in-memory accumulator; a closed
    /// bucket is written out.
    pub fn rebuild_bucket(&mut self, node_id: i64, tier: Tier, bucket: i64) -> rusqlite::Result<()> {
        let rows: Vec<(i64, Vec<u8>)> = {
            let mut st = self.conn.prepare_cached(
                "SELECT schema_id, data FROM frames_raw WHERE node_id = ?1 AND ts >= ?2 AND ts < ?3 ORDER BY ts",
            )?;
            st.query_map(params![node_id, bucket, bucket + tier.width_ms()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?
        };
        let Some(last_sid) = rows.last().map(|r| r.0) else { return Ok(()) };
        let cols = self.columns(last_sid)?.len();
        let mut acc = Acc::new(bucket, last_sid, cols);
        for (_, data) in rows.iter().filter(|r| r.0 == last_sid) {
            let v: Vec<f32> = (0..cols).map(|i| decode_at(data, i).unwrap_or(f32::NAN)).collect();
            acc.add(&v);
        }
        if self.open_bucket(node_id, tier) == Some(bucket) {
            self.acc.insert((node_id, tier), acc);
        } else {
            self.write_rollup(node_id, tier, &acc)?;
        }
        Ok(())
    }

    /// After a restart: rebuilds the accumulators of the newest bucket of each rollup tier from
    /// raw frames, so the bucket that was open when the hub stopped is not lost.
    pub fn resume(&mut self, node_id: i64) -> rusqlite::Result<()> {
        let Some(last) = self.latest_ts(node_id)? else { return Ok(()) };
        for tier in [Tier::M5, Tier::H1] {
            let bucket = last - last.rem_euclid(tier.width_ms());
            // Mark it open first so rebuild_bucket keeps it in memory.
            self.acc.insert((node_id, tier), Acc::new(bucket, 0, 0));
            self.rebuild_bucket(node_id, tier, bucket)?;
        }
        Ok(())
    }

    fn write_rollup(&self, node_id: i64, tier: Tier, a: &Acc) -> rusqlite::Result<()> {
        let sql = format!("INSERT OR REPLACE INTO {}(node_id, ts, schema_id, data) VALUES (?1, ?2, ?3, ?4)", tier.table());
        self.conn.prepare_cached(&sql)?.execute(params![node_id, a.bucket, a.schema_id, encode(&a.values())])?;
        Ok(())
    }

    /// Deletes rows older than `before_ts` from one tier, at most `limit` per call
    /// (small batches keep each write transaction short). Returns the number deleted.
    pub fn prune(&self, tier: Tier, before_ts: i64, limit: usize) -> rusqlite::Result<usize> {
        let sql = format!(
            "DELETE FROM {t} WHERE (node_id, ts) IN (SELECT node_id, ts FROM {t} WHERE ts < ?1 LIMIT ?2)",
            t = tier.table()
        );
        self.conn.prepare_cached(&sql)?.execute(params![before_ts, limit as i64])
    }

    /// One series over [from, to): (ts, value) with value = avg for rollup tiers.
    /// Missing samples come back as None.
    pub fn query(&mut self, node_id: i64, key: &str, from: i64, to: i64, tier: Tier) -> rusqlite::Result<Vec<(i64, Option<f32>)>> {
        let sql = format!("SELECT ts, schema_id, data FROM {} WHERE node_id = ?1 AND ts >= ?2 AND ts < ?3", tier.table());
        let rows: Vec<(i64, i64, Vec<u8>)> = {
            let mut st = self.conn.prepare_cached(&sql)?;
            st.query_map(params![node_id, from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?
        };
        let mut idx_cache: HashMap<i64, Option<usize>> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for (ts, sid, data) in rows {
            let idx = match idx_cache.get(&sid) {
                Some(i) => *i,
                None => {
                    let i = self.columns(sid)?.iter().position(|c| c == key);
                    idx_cache.insert(sid, i);
                    i
                }
            };
            let v = idx.and_then(|i| decode_at(&data, i * tier.stride())).filter(|x| !x.is_nan());
            out.push((ts, v));
        }
        Ok(out)
    }

    /// Size accounting: (page_count, freelist_count, page_size).
    pub fn pages(&self) -> rusqlite::Result<(i64, i64, i64)> {
        let pc = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let fl = self.conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let ps = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        Ok((pc, fl, ps))
    }

    pub fn count(&self, tier: Tier) -> rusqlite::Result<i64> {
        self.conn.query_row(&format!("SELECT count(*) FROM {}", tier.table()), [], |r| r.get(0))
    }

    pub fn latest_ts(&self, node_id: i64) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row("SELECT max(ts) FROM frames_raw WHERE node_id = ?1", [node_id], |r| r.get(0))
            .optional()
            .map(|o| o.flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("sm-store-{name}-{}.db", std::process::id()));
        for s in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{s}", p.display()));
        }
        p
    }

    #[test]
    fn roundtrip_rollup_and_prune() {
        let p = tmp("rt");
        let mut s = FrameStore::open(&p).unwrap();
        let n = s.node_id("mini").unwrap();
        let cols = vec!["a".to_string(), "b|k=v".to_string()];
        let sid = s.schema_id(n, 42, &cols).unwrap();
        assert_eq!(s.schema_id(n, 42, &cols).unwrap(), sid);
        // 0..10 min at 10 s: b is NaN in the first 5 minutes
        for i in 0..60 {
            let ts = i * 10_000;
            let b = if ts < 300_000 { f32::NAN } else { i as f32 };
            s.insert(n, ts, sid, &[i as f32, b]).unwrap();
        }
        // a third bucket flushes the second 5-minute bucket
        s.insert(n, 600_000, sid, &[0.0, 0.0]).unwrap();
        let raw = s.query(n, "a", 0, 100_000, Tier::Raw).unwrap();
        assert_eq!(raw.len(), 10);
        assert_eq!(raw[3], (30_000, Some(3.0)));
        let b = s.query(n, "b|k=v", 0, 10_000, Tier::Raw).unwrap();
        assert_eq!(b, vec![(0, None)]);
        let m5 = s.query(n, "a", 0, 600_000, Tier::M5).unwrap();
        assert_eq!(m5, vec![(0, Some(14.5)), (300_000, Some(44.5))]);
        let m5b = s.query(n, "b|k=v", 0, 600_000, Tier::M5).unwrap();
        assert_eq!(m5b[0].1, None);
        assert_eq!(s.query(n, "missing", 0, 600_000, Tier::Raw).unwrap()[0].1, None);
        assert_eq!(s.prune(Tier::Raw, 100_000, 3).unwrap(), 3);
        assert_eq!(s.prune(Tier::Raw, 100_000, 100).unwrap(), 7);
        assert_eq!(s.count(Tier::Raw).unwrap(), 51);
        drop(s);
        for x in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{x}", p.display()));
        }
    }

    #[test]
    fn tier_choice() {
        assert_eq!(Tier::for_span(24 * 3_600_000), Tier::Raw);
        assert_eq!(Tier::for_span(7 * 86_400_000), Tier::M5);
        assert_eq!(Tier::for_span(90 * 86_400_000), Tier::H1);
    }
}
