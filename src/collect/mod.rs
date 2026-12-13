//! Node and process metrics.
//!
//! macOS reads Mach / libproc / sysctl / IOKit through FFI, Linux reads procfs / sysfs.
//! Rules (docs/architecture.md §6.1):
//! - A value that could not be read this tick is NaN, never 0.
//! - A metric the platform does not have produces no series; `capabilities()` says why.
//! - Cumulative counters never leave the controller: `Rates` turns them into per-second rates
//!   and marks the interval after a reset (value went down, or the epoch changed) as NaN.
//! - At most `MAX_SERIES` series per node; extra series are dropped and counted.

use std::collections::HashMap;

use serde::Serialize;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;

pub const MAX_SERIES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Gauge,
    Rate,
    #[allow(dead_code)] // macOS memory pressure; Linux has no state series yet
    State,
    Info,
}

/// Identity of one column of a frame.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
pub struct Series {
    pub name: String,
    /// Sorted (key, value) pairs from closed sets: core index, mount, iface, device, sensor, service.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<(String, String)>,
    pub unit: String,
    pub kind: Kind,
}

impl Series {
    pub fn key(&self) -> String {
        let mut k = self.name.clone();
        for (a, b) in &self.labels {
            k.push('|');
            k.push_str(a);
            k.push('=');
            k.push_str(b);
        }
        k
    }
}

/// Why a metric is absent on this node.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Capability {
    pub metric: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub fn unavailable(metric: &'static str, reason: impl Into<String>) -> Capability {
    Capability { metric: metric.into(), available: false, reason: Some(reason.into()) }
}

pub fn available(metric: &'static str) -> Capability {
    Capability { metric: metric.into(), available: true, reason: None }
}

/// One sampling instant: ordered columns and their values.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Frame {
    pub ts_ms: i64,
    pub columns: Vec<Series>,
    pub values: Vec<f64>,
    /// Series dropped because of the cardinality cap.
    pub dropped: usize,
}

impl Frame {
    #[allow(dead_code)] // used by the hub's frame store
    /// Stable hash of the column list (FNV-1a over the series keys); the hub keys schemas on it.
    pub fn schema_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for c in &self.columns {
            for b in c.key().bytes().chain([0u8]) {
                h ^= b as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        }
        h
    }
}

/// Counter state for rate computation.
struct Prev {
    ts_ms: i64,
    value: u64,
    epoch: u64,
}

/// Turns cumulative counters into per-second rates, with reset detection.
#[derive(Default)]
pub struct Rates {
    prev: HashMap<String, Prev>,
    seen: std::collections::HashSet<String>,
}

impl Rates {
    /// Returns the rate since the previous sample of `key`, or NaN on the first sample,
    /// a counter reset (value decreased), an epoch change (reboot, process restart), or a
    /// non-positive interval.
    pub fn rate(&mut self, key: &str, ts_ms: i64, value: u64, epoch: u64) -> f64 {
        self.seen.insert(key.to_string());
        let out = match self.prev.get(key) {
            Some(p) if p.epoch == epoch && value >= p.value && ts_ms > p.ts_ms => {
                (value - p.value) as f64 * 1000.0 / (ts_ms - p.ts_ms) as f64
            }
            _ => f64::NAN,
        };
        self.prev.insert(key.to_string(), Prev { ts_ms, value, epoch });
        out
    }

    /// Forget counters not touched since the last call (interfaces or disks that went away).
    pub fn sweep(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        self.prev.retain(|k, _| seen.contains(k));
    }
}

/// Builds a frame; collectors push values in a deterministic order.
pub struct FrameBuilder<'a> {
    pub frame: Frame,
    pub rates: &'a mut Rates,
    /// Epoch for node-level counters (boot time in seconds).
    pub epoch: u64,
}

impl<'a> FrameBuilder<'a> {
    pub fn new(ts_ms: i64, rates: &'a mut Rates, epoch: u64) -> Self {
        FrameBuilder { frame: Frame { ts_ms, ..Default::default() }, rates, epoch }
    }

    pub fn push(&mut self, name: &str, labels: &[(&str, &str)], unit: &'static str, kind: Kind, value: f64) {
        if self.frame.columns.len() >= MAX_SERIES {
            self.frame.dropped += 1;
            return;
        }
        let mut labels: Vec<(String, String)> =
            labels.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        labels.sort();
        self.frame.columns.push(Series { name: name.to_string(), labels, unit: unit.to_string(), kind });
        self.frame.values.push(value);
    }

    pub fn gauge(&mut self, name: &str, labels: &[(&str, &str)], unit: &'static str, value: f64) {
        self.push(name, labels, unit, Kind::Gauge, value);
    }

    /// A cumulative counter becomes a `rate` series in units per second.
    pub fn counter(&mut self, name: &str, labels: &[(&str, &str)], unit: &'static str, raw: Option<u64>) {
        let mut key = name.to_string();
        for (a, b) in labels {
            key.push('|');
            key.push_str(a);
            key.push('=');
            key.push_str(b);
        }
        let ts = self.frame.ts_ms;
        let v = match raw {
            Some(r) => self.rates.rate(&key, ts, r, self.epoch),
            None => f64::NAN,
        };
        self.push(name, labels, unit, Kind::Rate, v);
    }

    pub fn finish(self) -> Frame {
        self.rates.sweep();
        self.frame
    }
}

/// Debug timing of one collector section (`SERVICE_MANAGER_LOG=debug`).
pub struct Lap(pub std::time::Instant);
impl Lap {
    pub fn mark(&mut self, what: &str) {
        if crate::util::enabled(crate::util::DEBUG) {
            crate::log!(crate::util::DEBUG, "collect", "{what}: {} us", self.0.elapsed().as_micros());
        }
        self.0 = std::time::Instant::now();
    }
}

/// The controller's own cost, reported with every frame. `collect_seconds` is the previous
/// tick's duration (the current one is still running).
#[derive(Default)]
pub struct SelfStats {
    last_cpu: Option<(i64, u64)>,
    last_collect_s: Option<f64>,
}

impl SelfStats {
    pub fn push(&mut self, b: &mut FrameBuilder<'_>) {
        let cpu_us = crate::util::self_cpu_us();
        let ts = b.frame.ts_ms;
        let cpu_rate = match self.last_cpu {
            Some((t, c)) if ts > t => (cpu_us.saturating_sub(c)) as f64 / 1e6 / ((ts - t) as f64 / 1000.0),
            _ => f64::NAN,
        };
        self.last_cpu = Some((ts, cpu_us));
        b.gauge("controller.rss_bytes", &[], "bytes", crate::util::self_mem_bytes() as f64);
        b.gauge("controller.cpu_rate", &[], "ratio", cpu_rate);
        b.gauge("controller.collect_seconds", &[], "s", self.last_collect_s.unwrap_or(f64::NAN));
    }

    pub fn tick_done(&mut self, started: std::time::Instant) {
        self.last_collect_s = Some(started.elapsed().as_secs_f64());
    }
}

/// Platform collector: one per node, holds whatever state its sources need between ticks.
pub trait Collector {
    fn collect(&mut self, b: &mut FrameBuilder<'_>);
    fn capabilities(&self) -> Vec<Capability>;
    /// Boot time (seconds since the epoch); used as the counter epoch.
    fn boot_time(&self) -> u64;
}

#[cfg(target_os = "macos")]
pub fn node_collector() -> Box<dyn Collector> {
    Box::new(macos::MacCollector::new())
}

#[cfg(target_os = "linux")]
pub fn node_collector() -> Box<dyn Collector> {
    Box::new(linux::LinuxCollector::new())
}

/// Collect one frame now.
pub fn collect_once(c: &mut dyn Collector, rates: &mut Rates) -> Frame {
    let epoch = c.boot_time();
    let mut b = FrameBuilder::new(crate::util::now_ms(), rates, epoch);
    c.collect(&mut b);
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_detect_resets() {
        let mut r = Rates::default();
        assert!(r.rate("x", 0, 100, 1).is_nan());
        assert_eq!(r.rate("x", 10_000, 600, 1), 50.0);
        // counter went down: reset interval is NaN, then normal again
        assert!(r.rate("x", 20_000, 10, 1).is_nan());
        assert_eq!(r.rate("x", 30_000, 110, 1), 10.0);
        // epoch changed (reboot) with a larger value: still NaN
        assert!(r.rate("x", 40_000, 5000, 2).is_nan());
        // same timestamp: NaN instead of division by zero
        assert!(r.rate("x", 40_000, 6000, 2).is_nan());
    }

    #[test]
    fn sweep_forgets_vanished_counters() {
        let mut r = Rates::default();
        r.rate("a", 0, 1, 1);
        r.rate("b", 0, 1, 1);
        r.sweep();
        r.rate("a", 1000, 2, 1);
        r.sweep();
        assert!(r.prev.contains_key("a") && !r.prev.contains_key("b"));
    }

    #[test]
    fn cardinality_cap() {
        let mut r = Rates::default();
        let mut b = FrameBuilder::new(0, &mut r, 1);
        for i in 0..MAX_SERIES + 5 {
            b.gauge("g", &[("i", &i.to_string())], "1", 1.0);
        }
        let f = b.finish();
        assert_eq!(f.columns.len(), MAX_SERIES);
        assert_eq!(f.dropped, 5);
    }

    #[test]
    fn schema_hash_changes_with_columns() {
        let mut r = Rates::default();
        let mut b = FrameBuilder::new(0, &mut r, 1);
        b.gauge("a", &[], "1", 1.0);
        let h1 = b.finish().schema_hash();
        let mut b = FrameBuilder::new(0, &mut r, 1);
        b.gauge("a", &[], "1", 2.0);
        assert_eq!(h1, b.finish().schema_hash());
        let mut b = FrameBuilder::new(0, &mut r, 1);
        b.gauge("a", &[("k", "v")], "1", 1.0);
        assert_ne!(h1, b.finish().schema_hash());
    }
}
