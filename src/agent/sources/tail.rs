//! Incremental file tailing that survives truncation (copytruncate) and replacement, ported from
//! `ams.ops.observe.logs.read_new` (AMS ec9baac): first sight starts at the end, a new inode or a
//! shorter file restarts at 0, at most `MAX_READ` per poll (a flood is skipped and counted, not
//! replayed), only complete lines are returned. Differences: offsets live in memory only; a file
//! that was missing at first sight and appears later is read from 0 (a service's first lines are
//! not skipped); a newline-less run longer than `MAX_LINE_BYTES` is returned as one line instead
//! of stalling the tailer.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::text::MAX_LINE_BYTES;

/// `ams.ops.observe.logs.MAX_READ`.
pub const MAX_READ: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub struct FileTail {
    pub path: PathBuf,
    inode: Option<u64>,
    offset: u64,
    seen_missing: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Batch {
    pub lines: Vec<String>,
    /// Bytes skipped because more than `MAX_READ` arrived since the last poll.
    pub skipped: u64,
    /// The file was truncated or replaced since the last poll.
    pub reset: bool,
}

#[cfg(unix)]
fn inode(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.ino()
}

impl FileTail {
    pub fn new(path: impl AsRef<Path>) -> FileTail {
        FileTail { path: path.as_ref().to_path_buf(), inode: None, offset: 0, seen_missing: false }
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// New complete lines since the last call (blocking I/O; call from `spawn_blocking`).
    pub fn read_new(&mut self) -> std::io::Result<Batch> {
        let mut f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.inode.is_none() {
                    self.seen_missing = true;
                }
                return Ok(Batch::default());
            }
            Err(e) => return Err(e),
        };
        let m = f.metadata()?;
        let (ino, size) = (inode(&m), m.len());
        let mut out = Batch::default();
        match self.inode {
            None => {
                self.inode = Some(ino);
                self.offset = if self.seen_missing { 0 } else { size };
            }
            Some(known) if known != ino || size < self.offset => {
                self.inode = Some(ino);
                self.offset = 0;
                out.reset = true;
            }
            Some(_) => {}
        }
        let mut start = self.offset;
        if size.saturating_sub(start) > MAX_READ {
            out.skipped = size - start - MAX_READ;
            start = size - MAX_READ;
        }
        if size <= start {
            self.offset = size;
            return Ok(out);
        }
        f.seek(SeekFrom::Start(start))?;
        let mut data = Vec::with_capacity((size - start) as usize);
        (&mut f).take(size - start).read_to_end(&mut data)?;
        let cut = match data.iter().rposition(|&b| b == b'\n') {
            Some(c) => c,
            None if data.len() > MAX_LINE_BYTES => {
                // One enormous unterminated line: hand it over rather than wait forever.
                self.offset = start + data.len() as u64;
                out.lines.push(String::from_utf8_lossy(&data[..MAX_LINE_BYTES]).into_owned());
                return Ok(out);
            }
            None => return Ok(out),
        };
        self.offset = start + cut as u64 + 1;
        let mut body = &data[..=cut];
        if out.skipped > 0
            && let Some(nl) = body.iter().position(|&b| b == b'\n')
            && nl < cut
        {
            body = &body[nl + 1..]; // drop the partial head after a skip
        }
        for raw in body.split(|&b| b == b'\n') {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let raw = &raw[..raw.len().min(MAX_LINE_BYTES)];
            let s = String::from_utf8_lossy(raw);
            if !s.trim().is_empty() {
                out.lines.push(s.into_owned());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sm-tail-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn append(p: &Path, s: &str) {
        std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
    }

    #[test]
    fn starts_at_end_then_follows_truncation_and_replacement() {
        let d = tmpdir("trunc");
        let p = d.join("stderr.log");
        append(&p, "old line\n");
        let mut t = FileTail::new(&p);
        assert_eq!(t.read_new().unwrap().lines, Vec::<String>::new(), "history is not replayed");
        append(&p, "one\ntwo\npart");
        assert_eq!(t.read_new().unwrap().lines, ["one", "two"]);
        append(&p, "ial\n\n  \nthree\r\n");
        assert_eq!(t.read_new().unwrap().lines, ["partial", "three"]);
        // copytruncate
        std::fs::OpenOptions::new().write(true).truncate(true).open(&p).unwrap();
        append(&p, "after\n");
        let b = t.read_new().unwrap();
        assert!(b.reset);
        assert_eq!(b.lines, ["after"]);
        // rename + new file (new inode), even if the new file is longer than the old offset
        std::fs::rename(&p, d.join("stderr.log.1")).unwrap();
        append(&p, "fresh file with a much longer first line than before\n");
        let b = t.read_new().unwrap();
        assert!(b.reset);
        assert_eq!(b.lines, ["fresh file with a much longer first line than before"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn missing_file_appearing_later_is_read_from_start() {
        let d = tmpdir("missing");
        let p = d.join("stdout.log");
        let mut t = FileTail::new(&p);
        assert_eq!(t.read_new().unwrap(), Batch::default());
        append(&p, "first\n");
        assert_eq!(t.read_new().unwrap().lines, ["first"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn flood_is_skipped_and_partial_head_dropped() {
        let d = tmpdir("flood");
        let p = d.join("stderr.log");
        append(&p, "");
        let mut t = FileTail::new(&p);
        t.read_new().unwrap();
        let line = "x".repeat(99) + "\n";
        let n = (MAX_READ as usize / 100) + 500;
        append(&p, &line.repeat(n));
        let b = t.read_new().unwrap();
        assert_eq!(b.skipped, (n * 100) as u64 - MAX_READ);
        assert!(b.lines.iter().all(|l| l.len() == 99));
        assert_eq!(t.offset(), (n * 100) as u64);
        // a giant unterminated line does not stall the tailer
        append(&p, &"y".repeat(MAX_LINE_BYTES + 10));
        let b = t.read_new().unwrap();
        assert_eq!(b.lines.len(), 1);
        assert_eq!(b.lines[0].len(), MAX_LINE_BYTES);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
