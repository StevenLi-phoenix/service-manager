//! Disk spool of pushed batches (architecture §2.1, §4).
//!
//! Every batch is appended to the spool before it is sent and removed once the hub acks it,
//! so a batch survives hub outages and controller restarts. Layout under `<state>/spool/`:
//! - `seg-<first batch, 20 digits>.jsonl`: append-only segments, one `Push` JSON per line
//!   (frames without `columns`); a segment rolls over at `seg_max` bytes.
//! - `schemas.json`: frame schemas by hash (columns are attached at send time when needed).
//! - `state.json`: `{next, acked}`; batch numbers stay monotonic across restarts.
//!
//! Total size is capped. Over the cap the oldest segment first loses its frames (events are
//! kept: they are small and carry crashes); a segment that has no frames left is deleted
//! with its events. Whatever was dropped is returned as a `Gap` for a `data.gap` event.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::collect::Series;
use crate::log;
use crate::model::proto::Push;
use crate::util::{INFO, WARN};

use super::fsutil::{mkdir_private, write_atomic};

#[derive(Debug, Clone)]
struct Seg {
    path: PathBuf,
    first: u64,
    last: u64,
    bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct Gap {
    pub dropped_frames: u64,
    pub dropped_events: u64,
    pub dropped_batches: u64,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

impl Gap {
    fn ts(&mut self, ts: i64) {
        self.from_ms = Some(self.from_ms.map_or(ts, |f| f.min(ts)));
        self.to_ms = Some(self.to_ms.map_or(ts, |t| t.max(ts)));
    }
    fn is_empty(&self) -> bool {
        self.dropped_frames == 0 && self.dropped_events == 0 && self.dropped_batches == 0
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SpoolState {
    next: u64,
    acked: u64,
}

pub struct Spool {
    dir: PathBuf,
    cap: u64,
    seg_max: u64,
    segs: VecDeque<Seg>,
    next: u64,
    acked: u64,
    /// Parsed unacked batches of the oldest segment.
    cache: Option<(PathBuf, VecDeque<Push>)>,
    /// Schemas by hash, oldest first.
    schemas: Vec<(u64, Vec<Series>)>,
}

const MAX_SCHEMAS: usize = 64;

impl Spool {
    pub fn open(dir: &Path, cap: u64) -> std::io::Result<Spool> {
        mkdir_private(dir)?;
        let mut names: Vec<PathBuf> = std::fs::read_dir(dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("seg-") && n.ends_with(".jsonl")))
            .collect();
        names.sort();
        let mut segs = VecDeque::new();
        for path in names {
            let raw = std::fs::read(&path)?;
            let batches: Vec<u64> = raw
                .split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .filter_map(|l| serde_json::from_slice::<BatchNo>(l).ok().map(|b| b.batch))
                .collect();
            if batches.is_empty() {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let first = *batches.iter().min().unwrap_or(&0);
            let last = *batches.iter().max().unwrap_or(&0);
            segs.push_back(Seg { path, first, last, bytes: raw.len() as u64 });
        }
        let st: Option<SpoolState> = std::fs::read(dir.join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let max_seen = segs.iter().map(|s| s.last).max().unwrap_or(0);
        let (mut next, mut acked) = match st {
            Some(s) => (s.next, s.acked),
            None => (max_seen + 1, segs.front().map(|s| s.first - 1).unwrap_or(0)),
        };
        next = next.max(max_seen + 1).max(1);
        acked = acked.min(next - 1);
        let schemas = std::fs::read(dir.join("schemas.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<(u64, Vec<Series>)>>(&b).ok())
            .unwrap_or_default();
        let mut s = Spool {
            dir: dir.to_path_buf(),
            cap,
            seg_max: (cap / 32).clamp(4 << 10, 1 << 20),
            segs,
            next,
            acked,
            cache: None,
            schemas,
        };
        s.drop_acked()?;
        log!(INFO, "spool", "opened {}: {} segments, {} bytes, next batch {}, acked {}", dir.display(), s.segs.len(), s.bytes(), s.next, s.acked);
        Ok(s)
    }

    pub fn bytes(&self) -> u64 {
        self.segs.iter().map(|s| s.bytes).sum()
    }

    /// Batches written but not acked (some may have been dropped by the cap).
    pub fn pending(&self) -> u64 {
        self.next - 1 - self.acked
    }

    pub fn schema(&self, hash: u64) -> Option<&Vec<Series>> {
        self.schemas.iter().rev().find(|(h, _)| *h == hash).map(|(_, c)| c)
    }

    /// Assigns the next batch number, strips frame columns into the schema table, appends.
    /// Returns the batch number and what the size cap dropped, if anything.
    pub fn append(&mut self, push: &mut Push) -> std::io::Result<(u64, Option<Gap>)> {
        push.batch = self.next;
        push.replay = false;
        let mut new_schema = false;
        for f in &mut push.frames {
            if let Some(cols) = f.columns.take() {
                if self.schema(f.schema_hash).is_none() {
                    self.schemas.push((f.schema_hash, cols));
                    new_schema = true;
                }
            }
        }
        if new_schema {
            if self.schemas.len() > MAX_SCHEMAS {
                let n = self.schemas.len() - MAX_SCHEMAS;
                self.schemas.drain(..n);
            }
            write_atomic(&self.dir.join("schemas.json"), &serde_json::to_vec(&self.schemas)?, 0o600)?;
        }
        let mut line = serde_json::to_vec(&*push)?;
        line.push(b'\n');
        let roll = self.segs.back().is_none_or(|s| s.bytes >= self.seg_max);
        if roll {
            let path = self.dir.join(format!("seg-{:020}.jsonl", push.batch));
            self.segs.push_back(Seg { path, first: push.batch, last: push.batch, bytes: 0 });
        }
        let seg = self.segs.back_mut().ok_or_else(|| std::io::Error::other("no segment"))?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&seg.path)?;
        f.write_all(&line)?;
        f.sync_data()?;
        seg.last = push.batch;
        seg.bytes += line.len() as u64;
        if let Some((p, q)) = &mut self.cache {
            if *p == seg.path {
                q.push_back(push.clone());
            }
        }
        self.next += 1;
        self.save_state()?;
        let gap = self.enforce_cap()?;
        Ok((push.batch, gap))
    }

    /// Oldest unacked batch, if any.
    pub fn peek(&mut self) -> std::io::Result<Option<Push>> {
        loop {
            let Some(front) = self.segs.front() else { return Ok(None) };
            let path = front.path.clone();
            if self.cache.as_ref().is_none_or(|(p, _)| *p != path) {
                let raw = std::fs::read(&path)?;
                let q: VecDeque<Push> = raw
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty())
                    .filter_map(|l| serde_json::from_slice::<Push>(l).ok())
                    .collect();
                self.cache = Some((path.clone(), q));
            }
            let acked = self.acked;
            let (_, q) = self.cache.as_mut().ok_or_else(|| std::io::Error::other("cache"))?;
            while q.front().is_some_and(|p| p.batch <= acked) {
                q.pop_front();
            }
            if let Some(p) = q.front() {
                return Ok(Some(p.clone()));
            }
            // Segment exhausted (fully acked or unreadable lines): drop it unless it is the
            // active one, which may still receive appends.
            if self.segs.len() == 1 {
                return Ok(None);
            }
            let s = self.segs.pop_front().ok_or_else(|| std::io::Error::other("segs"))?;
            let _ = std::fs::remove_file(&s.path);
            self.cache = None;
        }
    }

    pub fn ack(&mut self, batch: u64) -> std::io::Result<()> {
        if batch <= self.acked {
            return Ok(());
        }
        self.acked = batch.min(self.next - 1);
        if let Some((_, q)) = &mut self.cache {
            while q.front().is_some_and(|p| p.batch <= batch) {
                q.pop_front();
            }
        }
        self.drop_acked()?;
        self.save_state()
    }

    fn drop_acked(&mut self) -> std::io::Result<()> {
        while self.segs.front().is_some_and(|s| s.last <= self.acked) {
            let s = self.segs.pop_front().ok_or_else(|| std::io::Error::other("segs"))?;
            std::fs::remove_file(&s.path).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
            if self.cache.as_ref().is_some_and(|(p, _)| *p == s.path) {
                self.cache = None;
            }
        }
        Ok(())
    }

    fn save_state(&self) -> std::io::Result<()> {
        let st = SpoolState { next: self.next, acked: self.acked };
        write_atomic(&self.dir.join("state.json"), &serde_json::to_vec(&st)?, 0o600)
    }

    fn enforce_cap(&mut self) -> std::io::Result<Option<Gap>> {
        let mut gap = Gap::default();
        let mut i = 0;
        while self.bytes() > self.cap && self.segs.len() > 1 {
            // Pass 1: strip frames from the oldest segment that still has some.
            if i < self.segs.len() - 1 {
                let seg = self.segs[i].clone();
                let raw = std::fs::read(&seg.path)?;
                let mut out = Vec::with_capacity(raw.len() / 4);
                let mut stripped = 0u64;
                for l in raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                    let Ok(mut p) = serde_json::from_slice::<Push>(l) else { continue };
                    if p.batch <= self.acked {
                        continue;
                    }
                    for f in &p.frames {
                        gap.ts(f.ts_ms);
                    }
                    stripped += p.frames.len() as u64;
                    p.frames.clear();
                    out.extend(serde_json::to_vec(&p)?);
                    out.push(b'\n');
                }
                if stripped > 0 {
                    gap.dropped_frames += stripped;
                    write_atomic(&seg.path, &out, 0o600)?;
                    self.segs[i].bytes = out.len() as u64;
                    if self.cache.as_ref().is_some_and(|(p, _)| *p == seg.path) {
                        self.cache = None;
                    }
                }
                i += 1;
                continue;
            }
            // Pass 2: every older segment is frame-less already; delete the oldest whole.
            let s = self.segs.pop_front().ok_or_else(|| std::io::Error::other("segs"))?;
            let raw = std::fs::read(&s.path).unwrap_or_default();
            for l in raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                if let Ok(p) = serde_json::from_slice::<Push>(l) {
                    if p.batch > self.acked {
                        gap.dropped_batches += 1;
                        gap.dropped_events += p.events.len() as u64;
                        gap.dropped_frames += p.frames.len() as u64;
                        for f in &p.frames {
                            gap.ts(f.ts_ms);
                        }
                        for e in &p.events {
                            if let Some(t) = e.time_ms() {
                                gap.ts(t);
                            }
                        }
                    }
                }
            }
            std::fs::remove_file(&s.path)?;
            if self.cache.as_ref().is_some_and(|(p, _)| *p == s.path) {
                self.cache = None;
            }
            i = 0;
        }
        if gap.is_empty() {
            return Ok(None);
        }
        log!(WARN, "spool", "over {} bytes: dropped {} frames, {} events, {} batches", self.cap, gap.dropped_frames, gap.dropped_events, gap.dropped_batches);
        Ok(Some(gap))
    }
}

#[derive(Deserialize)]
struct BatchNo {
    batch: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::Kind;
    use crate::model::event::{Event, Severity};
    use crate::model::proto::WireFrame;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sm-spool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn push(ts: i64, nvals: usize, events: usize) -> Push {
        let cols = vec![Series { name: "x".into(), labels: vec![], unit: "1".into(), kind: Kind::Gauge }];
        Push {
            node: "n".into(),
            batch: 0,
            frames: vec![WireFrame { ts_ms: ts, schema_hash: 7, columns: Some(cols), values: vec![Some(1.0); nvals] }],
            events: (0..events).map(|_| Event::new("service.crashed", "/service-manager/n/t", Severity::Error)).collect(),
            snapshot: None,
            replay: false,
        }
    }

    #[test]
    fn append_peek_ack_and_restart() {
        let d = dir("basic");
        let mut s = Spool::open(&d, 1 << 20).unwrap();
        for i in 0..5 {
            let mut p = push(i, 4, 1);
            let (b, gap) = s.append(&mut p).unwrap();
            assert_eq!(b, i as u64 + 1);
            assert!(gap.is_none());
            assert!(p.frames[0].columns.is_none(), "columns go to the schema table");
        }
        assert_eq!(s.schema(7).unwrap()[0].name, "x");
        assert_eq!(s.peek().unwrap().unwrap().batch, 1);
        s.ack(2).unwrap();
        assert_eq!(s.peek().unwrap().unwrap().batch, 3);
        drop(s);
        // Restart: numbering continues, unacked batches replay in order.
        let mut s = Spool::open(&d, 1 << 20).unwrap();
        assert_eq!(s.pending(), 3);
        assert_eq!(s.peek().unwrap().unwrap().batch, 3);
        let mut p = push(9, 1, 0);
        assert_eq!(s.append(&mut p).unwrap().0, 6);
        s.ack(6).unwrap();
        assert!(s.peek().unwrap().is_none());
        assert_eq!(s.bytes(), 0);
        drop(s);
        let mut s = Spool::open(&d, 1 << 20).unwrap();
        assert_eq!(s.append(&mut push(10, 1, 0)).unwrap().0, 7, "monotonic after a full ack and restart");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cap_drops_frames_first_then_whole_batches() {
        let d = dir("cap");
        let cap = 64 << 10;
        let mut s = Spool::open(&d, cap).unwrap();
        let mut total_gap = Gap::default();
        let mut first_gap_events = None;
        for i in 0..400 {
            let (_, gap) = s.append(&mut push(1000 + i, 200, 1)).unwrap();
            assert!(s.bytes() <= cap, "{} > {cap}", s.bytes());
            if let Some(g) = gap {
                if first_gap_events.is_none() {
                    first_gap_events = Some(g.dropped_events);
                }
                total_gap.dropped_frames += g.dropped_frames;
                total_gap.dropped_events += g.dropped_events;
                total_gap.dropped_batches += g.dropped_batches;
                assert!(g.from_ms.unwrap() >= 1000, "gap starts at the oldest dropped frame");
            }
        }
        assert_eq!(first_gap_events, Some(0), "frames are dropped before any event");
        assert!(total_gap.dropped_frames > 0);
        // Replay still starts at the oldest surviving batch and runs in order.
        let mut last = 0;
        let mut seen = 0;
        while let Some(p) = s.peek().unwrap() {
            assert!(p.batch > last);
            last = p.batch;
            seen += 1;
            s.ack(p.batch).unwrap();
        }
        assert_eq!(last, 400);
        assert_eq!(seen + total_gap.dropped_batches, 400, "every batch is either replayed or counted as dropped");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
