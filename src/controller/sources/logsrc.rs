//! `log` source (architecture §8.1): tails a service's log files (or its Docker log stream),
//! classifies every line, signs WARNING-or-worse lines and passes them through [`LogGate`];
//! reported causes become `log.error` (ERROR/CRITICAL) or `log.warning` events with the line under
//! `data.untrusted`. Port of `ams.ops.engine.Engine._log_incidents` (AMS ec9baac): one report per
//! signature per batch, evidence = the line and the next 3 lines (14 for a traceback).
//!
//! `logs.gate = false` turns the gate off: every WARNING-or-worse line is reported, but at most
//! `UNGATED_MAX` per `UNGATED_WINDOW_S` per service (the rest are counted in `suppressed`), so a
//! flood cannot swamp the spool. Error-line counters are exposed as gauges either way.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::core::{Ctx, Gauge, lock};
use super::gate::{LogGate, PRUNE_KEEP_S};
use super::tail::FileTail;
use super::text::{LineSeverity, LogFormat, noteworthy, redact, signature};
use crate::model::event::sanitize_untrusted;
use crate::util::{DEBUG, WARN};

/// `ams.ops.engine.EVIDENCE_LINES` / `TRACE_LINES` / `_TRACE`.
const EVIDENCE_LINES: usize = 3;
const TRACE_LINES: usize = 14;
const TRACE_PREFIXES: [&str; 2] = ["Traceback", "ERROR: Exception"];
/// Bytes of one untrusted line in an event (architecture §10.1: 4 KiB).
const UNTRUSTED_LINE: usize = 4096;
const UNTRUSTED_CONTEXT: usize = 8192;
pub const UNGATED_MAX: u32 = 30;
pub const UNGATED_WINDOW_S: f64 = 600.0;
pub const POLL: Duration = Duration::from_secs(2);

pub fn sig_id(sig: &str) -> String {
    let h = Sha256::digest(sig.as_bytes());
    h.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Classifier + gate + counters for one service (or one node-level log source).
pub struct Processor {
    pub service: String,
    /// Whether events carry `service` (false for node-level log sources).
    pub is_service: bool,
    pub fmt: LogFormat,
    pub gated: bool,
    gate: LogGate,
    counts: HashMap<LineSeverity, u64>,
    skipped_bytes: u64,
    window_start: f64,
    window_sent: u32,
    suppressed: u64,
    last_prune: f64,
}

impl Processor {
    pub fn new(service: &str, is_service: bool, fmt: &str, gated: bool) -> Processor {
        Processor {
            service: service.into(),
            is_service,
            fmt: LogFormat::parse(fmt),
            gated,
            gate: LogGate::default(),
            counts: HashMap::new(),
            skipped_bytes: 0,
            window_start: f64::MIN,
            window_sent: 0,
            suppressed: 0,
            last_prune: 0.0,
        }
    }

    pub fn note_skipped(&mut self, bytes: u64) {
        self.skipped_bytes += bytes;
    }

    /// Processes one batch of lines from `stream`; emits through `ctx`. `now` in seconds.
    pub fn process(&mut self, ctx: &Ctx, stream: &str, lines: &[String], now: f64) {
        if now - self.last_prune > 3600.0 {
            self.last_prune = now;
            let n = self.gate.prune(now, PRUNE_KEEP_S);
            if n > 0 {
                crate::log!(DEBUG, "log", "{}: pruned {n} stale signatures", self.service);
            }
        }
        let mut seen: HashSet<String> = HashSet::new();
        for (idx, line) in lines.iter().enumerate() {
            let Some(sev) = noteworthy(line, self.fmt) else { continue };
            *self.counts.entry(sev).or_default() += 1;
            let sig = signature(&self.service, line);
            let (reason, count) = if self.gated {
                let Some((r, n)) = self.gate.observe(&sig, now) else { continue };
                if !seen.insert(sig.clone()) {
                    continue;
                }
                (r.as_str(), n)
            } else {
                if now - self.window_start >= UNGATED_WINDOW_S {
                    self.window_start = now;
                    self.window_sent = 0;
                }
                if self.window_sent >= UNGATED_MAX {
                    self.suppressed += 1;
                    continue;
                }
                self.window_sent += 1;
                ("UNGATED", 1)
            };
            let span = if TRACE_PREFIXES.iter().any(|p| line.trim_start().starts_with(p)) { TRACE_LINES } else { EVIDENCE_LINES };
            let ctx_lines: Vec<&str> = lines.iter().skip(idx + 1).take(span - 1).map(String::as_str).collect();
            self.emit(ctx, stream, line, sev, &sig, reason, count, &ctx_lines);
        }
        ctx.set_gauges(self.gauges());
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(&mut self, ctx: &Ctx, stream: &str, line: &str, sev: LineSeverity, sig: &str, reason: &str, count: usize, context: &[&str]) {
        let ty = if sev >= LineSeverity::Error { "log.error" } else { "log.warning" };
        let id = sig_id(sig);
        let context = sanitize_untrusted(&redact(&context.join("\n")), UNTRUSTED_CONTEXT);
        let mut data = json!({
            "reason": reason,
            "count": count,
            "level": sev.name(),
            "stream": stream,
            "signature_id": id,
            "untrusted": {
                "line": sanitize_untrusted(&redact(line), UNTRUSTED_LINE),
                "signature": sanitize_untrusted(&redact(sig), UNTRUSTED_LINE),
                "context": context,
            },
        });
        if self.suppressed > 0 {
            data["suppressed"] = json!(self.suppressed);
            self.suppressed = 0;
        }
        let mut ev = ctx.event(ty, sev.to_event()).correlation(&format!("log:{}:{id}", self.service));
        if self.is_service {
            data["links"] = json!({
                "service": format!("/v1/services/{}", self.service),
                "logs": format!("/v1/services/{}/logs?tail=200", self.service),
            });
            ev = ev.service(&self.service);
        } else {
            ev.subject = Some(format!("source/{}", ctx.id));
        }
        ctx.send(ev.data(data));
    }

    pub fn gauges(&self) -> Vec<Gauge> {
        let mut g = vec![];
        for (sev, label) in [(LineSeverity::Warning, "warning"), (LineSeverity::Error, "error"), (LineSeverity::Critical, "critical")] {
            g.push(Gauge::counter("log.lines", &[("service", &self.service), ("level", label)], *self.counts.get(&sev).unwrap_or(&0) as f64));
        }
        g.push(Gauge::new("log.skipped_bytes", &[("service", &self.service)], self.skipped_bytes as f64));
        g
    }
}

pub fn now_s() -> f64 {
    crate::util::now_ms() as f64 / 1000.0
}

fn stream_name(p: &std::path::Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "log".into())
}

struct Tailed {
    tail: Arc<Mutex<FileTail>>,
    busy: Arc<AtomicBool>,
    stream: String,
}

/// Polls files every [`POLL`]; each read runs on the blocking pool with a timeout, so a hung
/// filesystem marks this source failing without stalling the runtime.
pub async fn run_files(ctx: Ctx, paths: Vec<PathBuf>, mut proc: Processor, poll: Duration) {
    let files: Vec<Tailed> = paths
        .iter()
        .map(|p| Tailed { tail: Arc::new(Mutex::new(FileTail::new(p))), busy: Arc::default(), stream: stream_name(p) })
        .collect();
    loop {
        let mut err: Option<String> = None;
        for f in &files {
            if f.busy.swap(true, Ordering::AcqRel) {
                err = Some(format!("{}: previous read still blocked", lock(&f.tail).path.display()));
                continue;
            }
            let (tail, busy) = (f.tail.clone(), f.busy.clone());
            let job = tokio::task::spawn_blocking(move || {
                let r = lock(&tail).read_new();
                busy.store(false, Ordering::Release);
                r
            });
            match tokio::time::timeout(Duration::from_secs(10), job).await {
                Ok(Ok(Ok(b))) => {
                    if b.skipped > 0 {
                        crate::log!(WARN, "log", "{}: skipped {} bytes of a log flood ({})", proc.service, b.skipped, f.stream);
                        proc.note_skipped(b.skipped);
                    }
                    if !b.lines.is_empty() {
                        proc.process(&ctx, &f.stream, &b.lines, now_s());
                    }
                }
                Ok(Ok(Err(e))) => err = Some(format!("read {}: {e}", f.stream)),
                Ok(Err(e)) => err = Some(format!("read task: {e}")),
                Err(_) => err = Some(format!("read {}: timed out", f.stream)),
            }
        }
        match err {
            Some(e) => ctx.fail(&e),
            None => ctx.ok(),
        }
        tokio::time::sleep(poll).await;
    }
}

// ---- Docker ----------------------------------------------------------------------------------

/// Splits Docker's log stream (multiplexed 8-byte frame headers, or raw for TTY containers) into
/// complete lines per stream.
#[derive(Debug, Default)]
pub struct Demux {
    /// None until decided; Some(true) = multiplexed.
    pub mux: Option<bool>,
    buf: Vec<u8>,
    partial: [Vec<u8>; 2],
}

impl Demux {
    pub fn new(mux: Option<bool>) -> Demux {
        Demux { mux, ..Default::default() }
    }

    /// Feeds a chunk; returns (stream, line) pairs that are complete.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<(&'static str, String)> {
        self.buf.extend_from_slice(chunk);
        if self.mux.is_none() {
            if self.buf.len() < 8 {
                return vec![];
            }
            self.mux = Some(self.buf[0] <= 2 && self.buf[1..4] == [0, 0, 0]);
        }
        let mut out = vec![];
        if self.mux == Some(true) {
            while self.buf.len() >= 8 {
                let size = u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
                if self.buf.len() < 8 + size {
                    break;
                }
                let which = if self.buf[0] == 2 { 1 } else { 0 };
                let payload: Vec<u8> = self.buf.drain(..8 + size).skip(8).collect();
                self.push(which, &payload, &mut out);
            }
        } else {
            let data = std::mem::take(&mut self.buf);
            self.push(0, &data, &mut out);
        }
        out
    }

    fn push(&mut self, which: usize, data: &[u8], out: &mut Vec<(&'static str, String)>) {
        let name = if which == 1 { "stderr" } else { "stdout" };
        let p = &mut self.partial[which];
        p.extend_from_slice(data);
        while let Some(i) = p.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = p.drain(..=i).collect();
            let line = &line[..line.len() - 1];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let s = String::from_utf8_lossy(&line[..line.len().min(super::text::MAX_LINE_BYTES)]).into_owned();
            if !s.trim().is_empty() {
                out.push((name, s));
            }
        }
        if p.len() > super::text::MAX_LINE_BYTES {
            let s = String::from_utf8_lossy(&p[..super::text::MAX_LINE_BYTES]).into_owned();
            p.clear();
            out.push((name, s));
        }
    }
}

fn docker_sock() -> PathBuf {
    match std::env::var("DOCKER_HOST") {
        Ok(h) if h.starts_with("unix://") => PathBuf::from(&h["unix://".len()..]),
        _ => PathBuf::from(crate::runtime::docker::DEFAULT_SOCK),
    }
}

/// Streams `container`'s logs from now on; reconnects with backoff (container restarts end the
/// stream). Lines are processed per received chunk.
pub async fn run_docker(ctx: Ctx, container: String, mut proc: Processor) {
    use http_body_util::{BodyExt, Empty};
    use hyper::body::Bytes;
    use hyper_util::rt::TokioIo;

    let sock = docker_sock();
    let mut since = crate::util::now_ms() / 1000;
    let mut fails = 0u32;
    loop {
        let attempt = async {
            let mut client = crate::runtime::docker::Client::new(&sock);
            let api = client.ping().await?;
            let stream = tokio::net::UnixStream::connect(&sock).await.map_err(|e| format!("connect {}: {e}", sock.display()))?;
            let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(|e| format!("handshake: {e}"))?;
            let conn = tokio::spawn(async move {
                let _ = conn.await;
            });
            let path = format!(
                "/v{api}/containers/{}/logs?follow=1&stdout=1&stderr=1&timestamps=0&since={since}",
                crate::runtime::docker::qenc(&container)
            );
            let req = hyper::Request::get(&path).header("Host", "docker").body(Empty::<Bytes>::new()).map_err(|e| e.to_string())?;
            let resp = tx.send_request(req).await.map_err(|e| format!("GET logs: {e}"))?;
            if !resp.status().is_success() {
                conn.abort();
                return Err(format!("GET logs {container}: {}", resp.status()));
            }
            let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let mux = if ct.contains("multiplexed") {
                Some(true)
            } else if ct.contains("raw-stream") {
                Some(false)
            } else {
                None
            };
            crate::log!(DEBUG, "log", "{}: streaming docker logs of {container} ({ct})", proc.service);
            ctx.ok();
            let mut demux = Demux::new(mux);
            let mut body = resp.into_body();
            let res = loop {
                match body.frame().await {
                    None => break Ok(()),
                    Some(Err(e)) => break Err(format!("log stream: {e}")),
                    Some(Ok(fr)) => {
                        if let Ok(d) = fr.into_data() {
                            let lines = demux.feed(&d);
                            for stream in ["stdout", "stderr"] {
                                let ls: Vec<String> = lines.iter().filter(|(s, _)| *s == stream).map(|(_, l)| l.clone()).collect();
                                if !ls.is_empty() {
                                    proc.process(&ctx, stream, &ls, now_s());
                                }
                            }
                        }
                    }
                }
            };
            conn.abort();
            res
        };
        match attempt.await {
            Ok(()) => {
                fails = 0;
                crate::log!(DEBUG, "log", "{}: docker log stream ended; reconnecting", proc.service);
            }
            Err(e) => {
                fails = fails.saturating_add(1);
                ctx.fail(&e);
            }
        }
        since = crate::util::now_ms() / 1000;
        tokio::time::sleep(super::core::backoff(Duration::from_secs(1), fails).min(Duration::from_secs(60))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> (Ctx, tokio::sync::mpsc::UnboundedReceiver<crate::model::event::Event>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Ctx::new("mini".into(), tx, Arc::default(), "log:asr", "log"), rx)
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::model::event::Event>) -> Vec<crate::model::event::Event> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn gated_reports_new_once_per_batch_with_evidence() {
        let (c, mut rx) = ctx();
        let mut p = Processor::new("asr", true, "plain", true);
        p.process(&c, "stderr", &v(&["INFO ok", "ERROR db timeout after 3001 ms", "  detail 1", "ERROR db timeout after 3002 ms", "WARNING slow"]), 0.0);
        let evs = drain(&mut rx);
        assert_eq!(evs.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(), ["log.error", "log.warning"]);
        let e = &evs[0];
        assert_eq!(e.service.as_deref(), Some("asr"));
        assert_eq!(e.data["reason"], "NEW");
        assert_eq!(e.data["untrusted"]["line"], "ERROR db timeout after 3001 ms");
        assert_eq!(e.data["untrusted"]["context"], "  detail 1\nERROR db timeout after 3002 ms");
        assert_eq!(e.severity, crate::model::event::Severity::Error);
        // the same cause again later: counted, not reported
        p.process(&c, "stderr", &v(&["ERROR db timeout after 9999 ms"]), 60.0);
        assert!(drain(&mut rx).is_empty());
        // after 12 h of silence: BACK
        p.process(&c, "stderr", &v(&["ERROR db timeout after 1 ms"]), 13.0 * 3600.0);
        assert_eq!(drain(&mut rx)[0].data["reason"], "BACK");
        let g = p.gauges();
        assert!(g.contains(&Gauge::counter("log.lines", &[("service", "asr"), ("level", "error")], 4.0)));
    }

    #[test]
    fn untrusted_line_is_redacted_and_capped() {
        let (c, mut rx) = ctx();
        let mut p = Processor::new("asr", true, "auto", true);
        let long = format!("ERROR token=supersecret123 {}\x1b[31m", "x".repeat(10_000));
        p.process(&c, "stderr", &[long], 0.0);
        let e = &drain(&mut rx)[0];
        let line = e.data["untrusted"]["line"].as_str().unwrap();
        assert!(!line.contains("supersecret") && !line.contains('\x1b'));
        assert!(line.len() <= UNTRUSTED_LINE + 3);
    }

    #[test]
    fn ungated_is_rate_capped() {
        let (c, mut rx) = ctx();
        let mut p = Processor::new("asr", true, "plain", false);
        let lines: Vec<String> = (0..100).map(|i| format!("ERROR same thing {i}")).collect();
        p.process(&c, "stderr", &lines, 0.0);
        assert_eq!(drain(&mut rx).len(), UNGATED_MAX as usize);
        p.process(&c, "stderr", &v(&["ERROR later"]), UNGATED_WINDOW_S + 1.0);
        let e = drain(&mut rx);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].data["suppressed"], 70);
    }

    #[test]
    fn json_format_trusts_stated_level() {
        let (c, mut rx) = ctx();
        let mut p = Processor::new("asr", true, "json", true);
        p.process(&c, "stdout", &v(&[r#"{"level":"info","msg":"ERROR: not really"}"#, r#"{"level":"error","msg":"boom 1"}"#]), 0.0);
        let e = drain(&mut rx);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].data["untrusted"]["line"], r#"{"level":"error","msg":"boom 1"}"#);
    }

    /// factorio-bridge on mini, default format: tool errors reported at INFO produced one
    /// `log.error` per distinct message; a real error between them must still be reported.
    #[test]
    fn plain_format_reports_real_errors_not_info_payloads() {
        let (c, mut rx) = ctx();
        let mut p = Processor::new("factorio-bridge", true, "plain", true);
        let info = |id: u32| {
            format!(r#"2026-12-21 12:27:35,318 INFO factorio_mcp.multi {{"evt": "tool", "tool": "job_status", "ok": false, "error": "Error executing tool job_status: unknown job #{id}"}}"#)
        };
        let lines = [
            info(8438),
            "2026-12-21 12:27:36,001 ERROR factorio_mcp.hub session crashed".into(),
            "Traceback (most recent call last):".into(),
            "  File \"hub.py\", line 12, in run".into(),
            "RuntimeError: boom".into(),
            info(7814),
        ];
        p.process(&c, "stderr", &lines, 0.0);
        let evs = drain(&mut rx);
        assert_eq!(evs.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(), ["log.error"; 3]);
        assert_eq!(
            evs.iter().map(|e| e.data["untrusted"]["line"].as_str().unwrap()).collect::<Vec<_>>(),
            [lines[1].as_str(), lines[2].as_str(), lines[4].as_str()]
        );
        assert!(evs[1].data["untrusted"]["context"].as_str().unwrap().contains("RuntimeError: boom"));
    }

    #[test]
    fn demux_multiplexed_and_raw() {
        let mut frame = vec![2u8, 0, 0, 0, 0, 0, 0, 12];
        frame.extend_from_slice(b"err one\npart");
        let mut out = vec![1u8, 0, 0, 0, 0, 0, 0, 4];
        out.extend_from_slice(b"out\n");
        let mut d = Demux::new(None);
        let mut all = frame.clone();
        all.extend_from_slice(&out);
        let (a, b) = all.split_at(5);
        assert!(d.feed(a).is_empty());
        assert_eq!(d.feed(b), vec![("stderr", "err one".to_string()), ("stdout", "out".to_string())]);
        let mut tail = vec![2u8, 0, 0, 0, 0, 0, 0, 3];
        tail.extend_from_slice(b"ial");
        tail.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 1, b'\n']);
        assert_eq!(d.feed(&tail), vec![("stderr", "partial".to_string())]);
        let mut raw = Demux::new(None);
        assert_eq!(raw.feed(b"hello world\nsecond"), vec![("stdout", "hello world".to_string())]);
        assert_eq!(raw.feed(b"\n"), vec![("stdout", "second".to_string())]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_source_end_to_end() {
        let d = std::env::temp_dir().join(format!("sm-logsrc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("stderr.log");
        std::fs::write(&p, "ERROR before start\n").unwrap();
        let (c, mut rx) = ctx();
        let task = tokio::spawn(run_files(c, vec![p.clone()], Processor::new("asr", true, "plain", true), Duration::from_millis(20)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"ERROR after start 1234\n").unwrap();
        }
        let mut got = vec![];
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            got.extend(drain(&mut rx));
            if !got.is_empty() {
                break;
            }
        }
        task.abort();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data["untrusted"]["line"], "ERROR after start 1234");
        assert_eq!(got[0].data["stream"], "stderr");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
