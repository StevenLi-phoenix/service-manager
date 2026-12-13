//! Phase 0 experiment 5: fast-forward N nodes × C columns × D days of frames into a
//! FrameStore with rollups and retention, then measure file size, bytes written and
//! single-series query latency. Compares the result with the capacity model of
//! docs/architecture.md §7.1.

use std::path::PathBuf;
use std::time::Instant;

use serde_json::json;

use super::{FrameStore, Tier};
use crate::log;
use crate::util::INFO;

pub struct Opts {
    pub db: PathBuf,
    pub nodes: usize,
    pub cols: usize,
    pub days: u32,
    pub interval_s: u32,
    pub raw_days: u32,
    pub m5_days: u32,
    pub h1_days: u32,
    pub frames_per_commit: usize,
    pub queries: usize,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn pct(v: &mut [u64], q: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// Bytes this process has written to storage so far.
pub fn self_disk_written() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/io").ok()?;
        s.lines().find_map(|l| l.strip_prefix("write_bytes:")?.trim().parse().ok())
    }
    #[cfg(target_os = "macos")]
    {
        let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::proc_pid_rusage(std::process::id() as i32, libc::RUSAGE_INFO_V4, &mut ri as *mut _ as *mut libc::rusage_info_t)
        };
        (rc == 0).then_some(ri.ri_diskio_byteswritten)
    }
}

pub fn run(o: &Opts) -> rusqlite::Result<serde_json::Value> {
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", o.db.display()));
    }
    let mut st = FrameStore::open(&o.db)?;
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let columns: Vec<String> = (0..o.cols).map(|i| format!("sim.metric.{i}")).collect();
    let mut nodes = Vec::new();
    for n in 0..o.nodes {
        let id = st.node_id(&format!("node{n}"))?;
        let sid = st.schema_id(id, 0x51_u64 + n as u64, &columns)?;
        nodes.push((id, sid, vec![0f32; o.cols]));
    }

    let start: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z
    let step = o.interval_s as i64 * 1000;
    let total_steps = o.days as i64 * 86_400_000 / step;
    let w0 = self_disk_written().unwrap_or(0);
    let t0 = Instant::now();
    let mut insert_us: Vec<u64> = Vec::with_capacity(total_steps as usize * o.nodes / o.frames_per_commit.max(1) + 1);
    let mut pending = 0usize;
    let mut pruned = 0usize;
    st.conn.execute_batch("BEGIN")?;
    for s in 0..total_steps {
        let ts = start + s * step;
        for (id, sid, vals) in nodes.iter_mut() {
            for v in vals.iter_mut() {
                *v += rng.unit() - 0.5;
            }
            let mut frame = vals.clone();
            // ~2% missing cells
            for _ in 0..(o.cols / 50) {
                let i = rng.below(o.cols);
                frame[i] = f32::NAN;
            }
            let c0 = Instant::now();
            st.insert(*id, ts, *sid, &frame)?;
            pending += 1;
            if pending >= o.frames_per_commit {
                st.conn.execute_batch("COMMIT; BEGIN")?;
                pending = 0;
            }
            insert_us.push(c0.elapsed().as_micros() as u64);
        }
        // Hourly retention, in batches of 1000 rows.
        if (ts - start) % 3_600_000 == 0 {
            for (tier, days) in [(Tier::Raw, o.raw_days), (Tier::M5, o.m5_days), (Tier::H1, o.h1_days)] {
                let before = ts - days as i64 * 86_400_000;
                loop {
                    st.conn.execute_batch("COMMIT; BEGIN")?;
                    let n = st.prune(tier, before, 1000)?;
                    pruned += n;
                    if n < 1000 {
                        break;
                    }
                }
            }
        }
        if (ts - start) % 86_400_000 == 0 && s > 0 {
            let (pc, fl, ps) = st.pages()?;
            log!(INFO, "sim", "day {}: {:.1} MB used, {:.0} s elapsed", (ts - start) / 86_400_000, ((pc - fl) * ps) as f64 / 1e6, t0.elapsed().as_secs_f64());
        }
    }
    st.conn.execute_batch("COMMIT")?;
    let elapsed = t0.elapsed().as_secs_f64();
    st.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let written = self_disk_written().map(|w| w - w0);

    let (pc, fl, ps) = st.pages()?;
    let file_bytes = std::fs::metadata(&o.db).map(|m| m.len()).unwrap_or(0);
    let used = (pc - fl) * ps;
    // Capacity model (§7.1): raw 8640 × (4C + 30) B/day, rollups 288 or 24 × (12C + 30).
    let c = o.cols as f64;
    let per_day_raw = 86_400.0 / o.interval_s as f64 * (4.0 * c + 30.0);
    let kept = |d: u32| (d.min(o.days)) as f64;
    let model = o.nodes as f64
        * (per_day_raw * kept(o.raw_days) + 288.0 * (12.0 * c + 30.0) * kept(o.m5_days) + 24.0 * (12.0 * c + 30.0) * kept(o.h1_days));

    // Query latency, over the retained window.
    let end = start + total_steps * step;
    let mut bench = |span_ms: i64| -> rusqlite::Result<serde_json::Value> {
        let tier = Tier::for_span(span_ms);
        let mut lat = Vec::with_capacity(o.queries);
        let mut rows = 0usize;
        let earliest = end - o.raw_days.min(o.days) as i64 * 86_400_000;
        for _ in 0..o.queries {
            let (id, _, _) = &nodes[rng.below(nodes.len())];
            let key = &columns[rng.below(columns.len())];
            let lo = if tier == Tier::Raw { earliest } else { start };
            let room = (end - span_ms - lo).max(1);
            let from = lo + (rng.next() % room as u64) as i64;
            let q0 = Instant::now();
            let r = st.query(*id, key, from, from + span_ms, tier)?;
            lat.push(q0.elapsed().as_micros() as u64);
            rows = r.len();
        }
        Ok(json!({"tier": tier.table(), "rows": rows, "p50_us": pct(&mut lat, 0.5), "p95_us": pct(&mut lat, 0.95), "max_us": pct(&mut lat, 1.0)}))
    };
    let q24 = bench(86_400_000)?;
    let q7d = bench(7 * 86_400_000)?;
    let q30d = bench(30 * 86_400_000)?;

    Ok(json!({
        "target": crate::cli::target(),
        "nodes": o.nodes, "columns": o.cols, "days": o.days, "interval_s": o.interval_s,
        "retention_days": {"raw": o.raw_days, "5m": o.m5_days, "1h": o.h1_days},
        "frames_per_commit": o.frames_per_commit,
        "rows": {"raw": st.count(Tier::Raw)?, "5m": st.count(Tier::M5)?, "1h": st.count(Tier::H1)?},
        "pruned_rows": pruned,
        "file_bytes": file_bytes,
        "used_bytes": used,
        "freelist_bytes": fl * ps,
        "model_bytes": model as u64,
        "model_error": (used as f64 - model) / model,
        "written_bytes": written,
        "written_bytes_per_day": written.map(|w| w / o.days.max(1) as u64),
        "sim_seconds": elapsed,
        "insert_us": {"p50": pct(&mut insert_us, 0.5), "p99": pct(&mut insert_us, 0.99), "max": pct(&mut insert_us, 1.0)},
        "query_24h": q24,
        "query_7d": q7d,
        "query_30d": q30d,
        "rss_bytes": crate::util::self_mem_bytes(),
    }))
}
