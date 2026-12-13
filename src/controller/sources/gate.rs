//! Deterministic gates, ported from `ams.ops.gate` (AMS commit ec9baac) with the same thresholds
//! (`ams.ops.config.GateConfig`). Times are seconds as f64, like the Python, so replayed traces
//! give identical decisions.
//!
//! | AMS (Python)               | here                                                     |
//! |----------------------------|----------------------------------------------------------|
//! | `LogGate.observe`          | [`LogGate::observe`] (NEW / BACK / FLAP)                 |
//! | `LogGate.seed`             | [`LogGate::seed`]                                        |
//! | `LogGate.prune`            | [`LogGate::prune`] (plus an LRU cap of 1000 signatures)  |
//! | `JobGate.check`            | [`JobGate::check`] (launchd observer)                    |
//! | `HealthGate.check`         | [`HealthGate::check`] (launchd observer socket probes)   |

use std::collections::HashMap;

/// `ams.ops.config.GateConfig` defaults.
#[derive(Debug, Clone)]
pub struct GateConfig {
    pub new_window_s: f64,
    pub flap_window_s: f64,
    pub flap_count: usize,
    pub flap_cooldown_s: f64,
    pub job_repeat_s: f64,
    pub flap_runs: i64,
    pub flap_runs_window_s: f64,
    pub health_failures: u32,
}

impl Default for GateConfig {
    fn default() -> Self {
        GateConfig {
            new_window_s: 12.0 * 3600.0,
            flap_window_s: 3600.0,
            flap_count: 5,
            flap_cooldown_s: 6.0 * 3600.0,
            job_repeat_s: 1800.0,
            flap_runs: 3,
            flap_runs_window_s: 600.0,
            health_failures: 3,
        }
    }
}

/// `ams.ops.gate.HIST_CAP`.
pub const HIST_CAP: usize = 200;
/// Signatures remembered per gate (architecture §8.1: LRU 1000).
pub const MAX_SIGNATURES: usize = 1000;
/// `LogGate.prune` default keep.
pub const PRUNE_KEEP_S: f64 = 14.0 * 86400.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    New,
    Back,
    Flap,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::New => "NEW",
            Reason::Back => "BACK",
            Reason::Flap => "FLAP",
        }
    }
}

#[derive(Debug, Clone)]
struct SigEntry {
    last_seen: f64,
    hist: Vec<f64>,
    last_emit: f64,
}

#[derive(Debug, Clone)]
pub struct LogGate {
    cfg: GateConfig,
    sigs: HashMap<String, SigEntry>,
    cap: usize,
}

impl Default for LogGate {
    fn default() -> Self {
        LogGate::new(GateConfig::default())
    }
}

impl LogGate {
    pub fn new(cfg: GateConfig) -> LogGate {
        LogGate { cfg, sigs: HashMap::new(), cap: MAX_SIGNATURES }
    }

    pub fn len(&self) -> usize {
        self.sigs.len()
    }

    /// Baseline pass: remember the cause without reporting it.
    pub fn seed(&mut self, sig: &str, now: f64) {
        self.make_room(sig);
        let e = self.sigs.entry(sig.to_string()).or_insert(SigEntry { last_seen: now, hist: vec![], last_emit: 0.0 });
        e.last_seen = now;
        e.hist = vec![now];
    }

    /// Counts one occurrence; returns `(reason, count_in_window)` when it should be reported.
    pub fn observe(&mut self, sig: &str, now: f64) -> Option<(Reason, usize)> {
        let Some(e) = self.sigs.get_mut(sig) else {
            self.make_room(sig);
            self.sigs.insert(sig.to_string(), SigEntry { last_seen: now, hist: vec![now], last_emit: now });
            return Some((Reason::New, 1));
        };
        let gap = now - e.last_seen;
        let window = self.cfg.flap_window_s;
        let mut hist: Vec<f64> = e.hist.iter().copied().filter(|h| now - h < window).collect();
        if hist.len() > HIST_CAP {
            hist.drain(..hist.len() - HIST_CAP);
        }
        hist.push(now);
        e.hist = hist;
        e.last_seen = now;
        let n = e.hist.len();
        if gap > self.cfg.new_window_s {
            e.last_emit = now;
            return Some((Reason::Back, n));
        }
        if n >= self.cfg.flap_count && now - e.last_emit > self.cfg.flap_cooldown_s {
            e.last_emit = now;
            return Some((Reason::Flap, n));
        }
        None
    }

    /// Drops signatures not seen for `keep_s`; returns how many.
    pub fn prune(&mut self, now: f64, keep_s: f64) -> usize {
        let before = self.sigs.len();
        self.sigs.retain(|_, v| now - v.last_seen <= keep_s);
        before - self.sigs.len()
    }

    /// Evicts the least recently seen signature when inserting `sig` would exceed the cap.
    fn make_room(&mut self, sig: &str) {
        if self.sigs.len() < self.cap || self.sigs.contains_key(sig) {
            return;
        }
        let oldest = self
            .sigs
            .iter()
            .min_by(|a, b| a.1.last_seen.total_cmp(&b.1.last_seen))
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            self.sigs.remove(&k);
        }
    }
}

// ---- launchd job gate ------------------------------------------------------------------------

/// `ams.ops.observe.launchd.JobState`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobState {
    pub loaded: bool,
    pub state: String,
    pub pid: Option<i64>,
    pub runs: Option<i64>,
    pub last_exit: Option<i64>,
    pub last_signal: String,
    pub detail: String,
}

impl JobState {
    pub fn running(&self) -> bool {
        self.loaded && self.state == "running" && self.pid.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Running,
    Interval,
    Observe,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobIncident {
    /// Not running for two ticks; repeated every `job_repeat_s` while it stays down.
    Down { down_for_s: f64 },
    /// `runs` grew by `restarts` inside `flap_runs_window_s`.
    Storm { restarts: i64 },
    /// An interval job's last run exited non-zero (once per (exit, runs)).
    Exit { code: i64 },
}

#[derive(Debug, Clone, Default)]
struct JobSt {
    down_since: Option<f64>,
    down_ticks: u32,
    last_report: Option<f64>,
    runs_hist: Vec<(f64, i64)>,
    storm_report: Option<f64>,
    reported_exit: Option<(Option<i64>, Option<i64>)>,
}

fn due(last: Option<f64>, now: f64, interval: f64) -> bool {
    last.is_none_or(|l| now - l >= interval)
}

#[derive(Debug, Default)]
pub struct JobGate {
    cfg: GateConfig,
    st: JobSt,
}

impl JobGate {
    pub fn new(cfg: GateConfig) -> JobGate {
        JobGate { cfg, st: JobSt::default() }
    }

    pub fn check(&mut self, expect: Expect, job: &JobState, now: f64) -> Vec<JobIncident> {
        let mut out = vec![];
        let st = &mut self.st;
        match expect {
            Expect::Observe => return out,
            Expect::Running => {
                if !job.running() {
                    st.down_since.get_or_insert(now);
                    st.down_ticks += 1;
                    if st.down_ticks >= 2 && due(st.last_report, now, self.cfg.job_repeat_s) {
                        st.last_report = Some(now);
                        out.push(JobIncident::Down { down_for_s: now - st.down_since.unwrap_or(now) });
                    }
                } else {
                    st.down_since = None;
                    st.down_ticks = 0;
                    st.last_report = None;
                }
                if let Some(runs) = job.runs {
                    st.runs_hist.retain(|(t, _)| now - t <= self.cfg.flap_runs_window_s);
                    st.runs_hist.push((now, runs));
                    let min = st.runs_hist.iter().map(|(_, r)| *r).min().unwrap_or(runs);
                    let grew = runs - min;
                    if grew >= self.cfg.flap_runs && due(st.storm_report, now, self.cfg.job_repeat_s) {
                        st.storm_report = Some(now);
                        out.push(JobIncident::Storm { restarts: grew });
                    }
                }
            }
            Expect::Interval => {
                let key = (job.last_exit, job.runs);
                match job.last_exit {
                    Some(code) if code != 0 => {
                        if st.reported_exit != Some(key) {
                            st.reported_exit = Some(key);
                            out.push(JobIncident::Exit { code });
                        }
                    }
                    _ => st.reported_exit = None,
                }
            }
        }
        out
    }
}

/// `ams.ops.gate.HealthGate` for one probe target.
#[derive(Debug, Default)]
pub struct HealthGate {
    cfg: GateConfig,
    fails: u32,
    last_report: Option<f64>,
}

impl HealthGate {
    pub fn new(cfg: GateConfig) -> HealthGate {
        HealthGate { cfg, fails: 0, last_report: None }
    }
    /// Returns the consecutive failure count when an incident should be reported.
    pub fn check(&mut self, ok: bool, now: f64) -> Option<u32> {
        if ok {
            self.fails = 0;
            self.last_report = None;
            return None;
        }
        self.fails += 1;
        if self.fails >= self.cfg.health_failures && due(self.last_report, now, self.cfg.job_repeat_s) {
            self.last_report = Some(now);
            return Some(self.fails);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const H: f64 = 3600.0;

    #[test]
    fn replays_ams_log_gate_traces() {
        let p: Value = serde_json::from_str(include_str!("testdata/parity.json")).unwrap();
        let mut emits = 0;
        for (i, trace) in p["gate"].as_array().unwrap().iter().enumerate() {
            let mut g = LogGate::default();
            for step in trace.as_array().unwrap() {
                let sig = step["sig"].as_str().unwrap();
                let t = step["t"].as_f64().unwrap();
                let got = g.observe(sig, t).map(|(r, n)| (r.as_str().to_string(), n as u64));
                let want = step["emit"].as_array().map(|a| (a[0].as_str().unwrap().to_string(), a[1].as_u64().unwrap()));
                assert_eq!(got, want, "trace {i} sig {sig} t {t}");
                emits += got.is_some() as usize;
            }
        }
        assert!(emits > 100);
    }

    // tests/ops/test_ops_gate.py, verbatim.
    #[test]
    fn log_new_then_silent_then_back() {
        let mut g = LogGate::default();
        assert_eq!(g.observe("sig", 0.0).unwrap().0, Reason::New);
        assert_eq!(g.observe("sig", 10.0), None);
        assert_eq!(g.observe("sig", 20.0), None);
        assert_eq!(g.observe("sig", 13.0 * H).unwrap().0, Reason::Back);
    }

    #[test]
    fn log_flap_reports_once_per_cooldown() {
        let mut g = LogGate::default();
        assert_eq!(g.observe("sig", 0.0).unwrap().0, Reason::New);
        for i in 1..8 {
            assert_eq!(g.observe("sig", 60.0 * i as f64), None);
        }
        let base = 7.0 * H;
        let got: Vec<_> = (0..12).filter_map(|i| g.observe("sig", base + 60.0 * i as f64)).collect();
        assert_eq!(got, vec![(Reason::Flap, 5)]);
    }

    #[test]
    fn seeded_signature_is_not_new() {
        let mut g = LogGate::default();
        g.seed("sig", 0.0);
        assert_eq!(g.observe("sig", 100.0), None);
    }

    #[test]
    fn prune_drops_old_signatures() {
        let mut g = LogGate::default();
        g.observe("a", 0.0);
        g.observe("b", 20.0 * 86400.0);
        assert_eq!(g.prune(20.0 * 86400.0, PRUNE_KEEP_S), 1);
        assert_eq!(g.observe("a", 20.0 * 86400.0 + 1.0).unwrap().0, Reason::New);
    }

    #[test]
    fn lru_cap_evicts_least_recently_seen() {
        let mut g = LogGate::default();
        for i in 0..MAX_SIGNATURES {
            g.observe(&format!("s{i}"), i as f64);
        }
        g.observe("s0", 5000.0); // refresh s0; s1 is now the oldest
        assert_eq!(g.observe("new", 5001.0).unwrap().0, Reason::New);
        assert_eq!(g.len(), MAX_SIGNATURES);
        assert_eq!(g.observe("s0", 5002.0), None);
        assert_eq!(g.observe("s1", 5003.0).unwrap().0, Reason::New);
    }

    fn up(runs: i64, pid: i64) -> JobState {
        JobState { loaded: true, state: "running".into(), pid: Some(pid), runs: Some(runs), last_exit: Some(0), ..Default::default() }
    }

    #[test]
    fn job_down_has_one_tick_grace_and_repeat_interval() {
        let mut g = JobGate::new(GateConfig::default());
        let down = JobState { loaded: true, state: "not running".into(), runs: Some(1), last_exit: Some(-9), ..Default::default() };
        assert!(g.check(Expect::Running, &down, 0.0).is_empty());
        assert!(matches!(g.check(Expect::Running, &down, 30.0)[..], [JobIncident::Down { .. }]));
        assert!(g.check(Expect::Running, &down, 60.0).is_empty());
        assert!(matches!(g.check(Expect::Running, &down, 30.0 + 1800.0)[..], [JobIncident::Down { .. }]));
    }

    #[test]
    fn job_recovery_clears_state() {
        let mut g = JobGate::new(GateConfig::default());
        let down = JobState { loaded: false, detail: "Could not find service".into(), ..Default::default() };
        g.check(Expect::Running, &down, 0.0);
        g.check(Expect::Running, &down, 30.0);
        assert!(g.check(Expect::Running, &up(1, 10), 60.0).is_empty());
        g.check(Expect::Running, &down, 90.0);
        assert!(matches!(g.check(Expect::Running, &down, 120.0)[..], [JobIncident::Down { .. }]));
    }

    #[test]
    fn restart_storm() {
        let mut g = JobGate::new(GateConfig::default());
        assert!(g.check(Expect::Running, &up(1, 10), 0.0).is_empty());
        assert!(g.check(Expect::Running, &up(2, 10), 100.0).is_empty());
        assert_eq!(g.check(Expect::Running, &up(4, 11), 200.0), vec![JobIncident::Storm { restarts: 3 }]);
        assert!(g.check(Expect::Running, &up(6, 10), 300.0).is_empty());
    }

    #[test]
    fn slow_restarts_are_not_a_storm() {
        let mut g = JobGate::new(GateConfig::default());
        for i in 0..5 {
            assert!(g.check(Expect::Running, &up(i + 1, 10), i as f64 * H).is_empty());
        }
    }

    #[test]
    fn interval_job_reports_each_new_failed_run_once() {
        let mut g = JobGate::new(GateConfig::default());
        let st = |runs, exit| JobState { loaded: true, state: "not running".into(), runs: Some(runs), last_exit: Some(exit), ..Default::default() };
        assert_eq!(g.check(Expect::Interval, &st(5, 1), 0.0), vec![JobIncident::Exit { code: 1 }]);
        assert!(g.check(Expect::Interval, &st(5, 1), 30.0).is_empty());
        assert!(g.check(Expect::Interval, &st(6, 0), 60.0).is_empty());
        assert_eq!(g.check(Expect::Interval, &st(7, 1), 90.0), vec![JobIncident::Exit { code: 1 }]);
    }

    #[test]
    fn observe_only_never_opens_job_incidents() {
        assert!(JobGate::new(GateConfig::default()).check(Expect::Observe, &JobState::default(), 0.0).is_empty());
    }

    #[test]
    fn health_needs_consecutive_failures() {
        let mut h = HealthGate::new(GateConfig::default());
        assert_eq!(h.check(false, 0.0), None);
        assert_eq!(h.check(true, 30.0), None);
        assert_eq!(h.check(false, 60.0), None);
        assert_eq!(h.check(false, 90.0), None);
        assert_eq!(h.check(false, 120.0), Some(3));
        assert_eq!(h.check(false, 150.0), None);
    }
}
