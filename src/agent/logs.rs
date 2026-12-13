//! Service log files on macOS (`<logs_dir>/<id>/{stdout,stderr}.log`, written by launchd):
//! tail/grep/since queries and copytruncate rotation.
//!
//! Rotation copies the live file to `.1` (shifting older generations up to `.keep`) and then
//! truncates the live file in place. launchd opened it with O_APPEND, so the service keeps
//! writing from offset 0 after the truncation (Phase 0, docs/evidence/phase0-launchd.md).
//! Lines written between the copy and the truncate are lost; that window is a few ms.

// Service log files exist only for launchd services; Linux uses Docker logs.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::model::event::{parse_rfc3339_ms, sanitize_untrusted};

pub const STREAMS: [&str; 2] = ["stdout", "stderr"];
/// Never scan more than this many bytes per file looking for matches.
const SCAN_LIMIT: u64 = 32 << 20;
const CHUNK: usize = 64 << 10;

#[derive(Debug, Clone)]
pub struct Query {
    pub tail: usize,
    pub since_ms: Option<i64>,
    pub grep: Option<String>,
    pub max_bytes: usize,
}

#[derive(Debug, Serialize, Default, PartialEq)]
pub struct Chunk {
    /// Matching lines per stream, oldest first.
    pub streams: std::collections::BTreeMap<String, Vec<String>>,
    pub truncated: bool,
}

pub fn files(dir: &Path, stream: &str, keep: u32) -> Vec<PathBuf> {
    let mut v = vec![dir.join(format!("{stream}.log"))];
    for i in 1..=keep.max(1) {
        v.push(dir.join(format!("{stream}.log.{i}")));
    }
    v
}

/// Leading timestamp of a line, if it starts with one (RFC 3339 UTC or `YYYY-MM-DD HH:MM:SS`
/// taken as UTC). Lines without one inherit the age of their neighbours.
fn line_ts(line: &str) -> Option<i64> {
    let t = line.trim_start_matches(['[', ' ']);
    let tok = t.get(..30.min(t.len()))?;
    let end = tok.find([' ', ']', ',']).unwrap_or(tok.len());
    let first = &tok[..end];
    if first.len() >= 20 && first.ends_with('Z') {
        return parse_rfc3339_ms(first);
    }
    // "2026-12-13 02:31:07[.123]" → treat as UTC
    if t.len() >= 19 && t.as_bytes()[10] == b' ' && t.as_bytes()[4] == b'-' {
        let s = format!("{}T{}Z", &t[..10], &t[11..19]);
        return parse_rfc3339_ms(&s);
    }
    None
}

/// Reads lines of `path` backwards, newest first, calling `f` until it returns false.
fn rev_lines(path: &Path, mut f: impl FnMut(&str) -> bool) -> std::io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let floor = len.saturating_sub(SCAN_LIMIT);
    let mut pos = len;
    let mut carry: Vec<u8> = Vec::new();
    while pos > floor {
        let n = ((pos - floor) as usize).min(CHUNK);
        pos -= n as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; n];
        file.read_exact(&mut buf)?;
        buf.extend_from_slice(&carry);
        // Above the file start, everything before the first newline is a partial line that
        // continues in the previous chunk.
        let (head, body) = if pos == 0 {
            (Vec::new(), &buf[..])
        } else {
            match buf.iter().position(|b| *b == b'\n') {
                Some(i) => (buf[..i].to_vec(), &buf[i + 1..]),
                None => {
                    carry = buf;
                    continue;
                }
            }
        };
        for line in body.rsplit(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            if !f(&String::from_utf8_lossy(line)) {
                return Ok(false);
            }
        }
        carry = head;
    }
    Ok(true)
}

/// Last `tail` lines per stream that match `grep` (substring) and are not older than `since`,
/// scanning rotated generations when the live file has too few. Total output ≤ `max_bytes`
/// (oldest lines are dropped first). Lines are untrusted: control characters are stripped.
pub fn query(dir: &Path, keep: u32, q: &Query) -> Chunk {
    let mut out = Chunk::default();
    let tail = q.tail.clamp(1, 10_000);
    let per_stream_budget = q.max_bytes.max(256) / STREAMS.len();
    for stream in STREAMS {
        let mut lines: Vec<String> = Vec::new();
        let mut bytes = 0usize;
        'files: for path in files(dir, stream, keep) {
            let Ok(md) = std::fs::metadata(&path) else { continue };
            if let (Some(since), Ok(m)) = (q.since_ms, md.modified()) {
                let mtime = m.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
                if mtime < since {
                    break 'files; // this and older generations end before `since`
                }
            }
            let mut stop = false;
            let _ = rev_lines(&path, |line| {
                if let (Some(since), Some(ts)) = (q.since_ms, line_ts(line)) {
                    if ts < since {
                        stop = true;
                        return false;
                    }
                }
                if q.grep.as_deref().is_some_and(|g| !line.contains(g)) {
                    return true;
                }
                let l = sanitize_untrusted(line, 4096);
                if bytes + l.len() + 1 > per_stream_budget {
                    out.truncated = true;
                    stop = true;
                    return false;
                }
                bytes += l.len() + 1;
                lines.push(l);
                if lines.len() >= tail {
                    stop = true;
                    return false;
                }
                true
            });
            if stop {
                break;
            }
        }
        lines.reverse();
        out.streams.insert(stream.to_string(), lines);
    }
    out
}

/// Last `max` bytes of a file as sanitized text (crash events carry the stderr tail).
pub fn tail_bytes(path: &Path, max: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf).ok()?;
    let s = String::from_utf8_lossy(&buf);
    // Start at a line boundary when we cut into the middle of one.
    let s = if start > 0 { s.split_once('\n').map(|x| x.1).unwrap_or(&s) } else { &s };
    Some(sanitize_untrusted(s, max as usize))
}

/// Copytruncate rotation of one file. Returns the bytes rotated (0 = nothing to do).
pub fn rotate_file(path: &Path, keep: u32, force: bool, max_bytes: u64) -> std::io::Result<u64> {
    let Ok(md) = std::fs::metadata(path) else { return Ok(0) };
    let size = md.len();
    if size == 0 || (!force && size <= max_bytes) {
        return Ok(0);
    }
    let generation = |i: u32| PathBuf::from(format!("{}.{i}", path.display()));
    if keep > 0 {
        let _ = std::fs::remove_file(generation(keep));
        for i in (1..keep).rev() {
            if generation(i).exists() {
                std::fs::rename(generation(i), generation(i + 1))?;
            }
        }
        std::fs::copy(path, generation(1))?;
    }
    // Truncate in place: launchd keeps its O_APPEND descriptor.
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.set_len(0)?;
    Ok(size)
}

/// Rotates both streams of a service; returns (file, bytes) for each rotated file.
pub fn rotate_service(dir: &Path, keep: u32, max_bytes: u64, force: bool) -> Vec<(String, u64)> {
    let mut out = vec![];
    for s in STREAMS {
        let p = dir.join(format!("{s}.log"));
        match rotate_file(&p, keep, force, max_bytes) {
            Ok(0) => {}
            Ok(n) => out.push((p.display().to_string(), n)),
            Err(e) => crate::log!(crate::util::WARN, "logs", "rotate {}: {e}", p.display()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sm-logs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tail_grep_since_and_rotation() {
        let d = setup("q");
        let mut s = String::new();
        let base = parse_rfc3339_ms("2026-12-13T00:00:00.000Z").unwrap();
        for i in 0..5000 {
            s.push_str(&format!("{} line {i} {}\n", crate::util::rfc3339(base + i * 1000), if i % 7 == 0 { "ERROR boom" } else { "ok" }));
        }
        std::fs::write(d.join("stdout.log"), &s).unwrap();
        std::fs::write(d.join("stderr.log"), "e1\ne2\x1b[31m\ne3").unwrap();
        let q = Query { tail: 3, since_ms: None, grep: None, max_bytes: 1 << 20 };
        let c = query(&d, 2, &q);
        assert_eq!(c.streams["stderr"], ["e1", "e2[31m", "e3"]);
        assert!(c.streams["stdout"][2].contains("line 4999 "));
        let q = Query { tail: 2, since_ms: None, grep: Some("ERROR".into()), max_bytes: 1 << 20 };
        let c = query(&d, 2, &q);
        assert!(c.streams["stdout"][0].contains("line 4991 ") && c.streams["stdout"][1].contains("line 4998 "), "{:?}", c.streams);
        let since = base + 4998 * 1000;
        let q = Query { tail: 100, since_ms: Some(since), grep: None, max_bytes: 1 << 20 };
        let c = query(&d, 2, &q);
        assert_eq!(c.streams["stdout"].len(), 2, "{:?}", c.streams["stdout"]);
        // Byte cap drops the oldest lines and says so.
        let q = Query { tail: 1000, since_ms: None, grep: None, max_bytes: 1000 };
        let c = query(&d, 2, &q);
        assert!(c.truncated);
        assert!(c.streams["stdout"].iter().map(|l| l.len() + 1).sum::<usize>() <= 500);
        assert!(c.streams["stdout"].last().unwrap().contains("line 4999 "));

        // Rotation: copytruncate keeps `keep` generations.
        let p = d.join("stderr.log");
        assert_eq!(rotate_file(&p, 2, false, 1 << 20).unwrap(), 0, "below max: untouched");
        assert!(rotate_file(&p, 2, true, 1 << 20).unwrap() > 0);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        std::fs::write(&p, "second\n").unwrap();
        rotate_file(&p, 2, true, 0).unwrap();
        std::fs::write(&p, "third\n").unwrap();
        rotate_file(&p, 2, true, 0).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("stderr.log.1")).unwrap(), "third\n");
        assert_eq!(std::fs::read_to_string(d.join("stderr.log.2")).unwrap(), "second\n");
        assert!(!d.join("stderr.log.3").exists());
        // Queries continue into rotated generations.
        let q = Query { tail: 2, since_ms: None, grep: None, max_bytes: 1 << 20 };
        assert_eq!(query(&d, 2, &q).streams["stderr"], ["second", "third"]);
        assert_eq!(tail_bytes(&d.join("stdout.log"), 60).unwrap().lines().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
