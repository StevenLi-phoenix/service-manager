//! Per-container metrics straight from cgroup v2 (architecture.md §5.3): the cgroup path comes
//! from `/proc/<pid>/cgroup` (`0::` line), network from `/proc/<pid>/net/dev` (the container's
//! netns). All files are world-readable, so this works without root.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use serde::Serialize;

#[derive(Debug, Default, Clone, Serialize)]
pub struct Sample {
    pub cgroup: String,
    pub cpu_usage_usec: u64,
    pub memory_current: u64,
    /// memory.current - inactive_file (what `docker stats` shows as usage).
    pub memory_used: u64,
    pub memory_max: Option<u64>,
    pub oom_kill: u64,
    pub io_rbytes: u64,
    pub io_wbytes: u64,
    pub net_rx_bytes: Option<u64>,
    pub net_tx_bytes: Option<u64>,
    pub net_error: Option<String>,
    pub pids_current: Option<u64>,
}

/// Value of `key` in a flat-keyed file (`cpu.stat`, `memory.events`, `memory.stat`).
pub fn kv(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == key).then(|| it.next()?.parse().ok()).flatten()
    })
}

/// Sums `rbytes=` / `wbytes=` over all devices of `io.stat`.
pub fn io_totals(text: &str) -> (u64, u64) {
    let (mut r, mut w) = (0, 0);
    for f in text.split_whitespace() {
        if let Some(v) = f.strip_prefix("rbytes=") {
            r += v.parse::<u64>().unwrap_or(0);
        } else if let Some(v) = f.strip_prefix("wbytes=") {
            w += v.parse::<u64>().unwrap_or(0);
        }
    }
    (r, w)
}

/// Sums rx/tx bytes over all interfaces except `lo` in `/proc/net/dev` format.
pub fn net_totals(text: &str) -> (u64, u64) {
    let (mut rx, mut tx) = (0, 0);
    for l in text.lines().skip(2) {
        let Some((ifc, rest)) = l.split_once(':') else { continue };
        if ifc.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 9 {
            rx += f[0];
            tx += f[8];
        }
    }
    (rx, tx)
}

/// `0::/system.slice/docker-<id>.scope` → `/system.slice/docker-<id>.scope`.
pub fn unified_path(proc_cgroup: &str) -> Option<String> {
    proc_cgroup.lines().find_map(|l| l.strip_prefix("0::").map(|p| p.trim().to_string()))
}

#[cfg(target_os = "linux")]
pub fn sample(pid: i64) -> Result<Sample, String> {
    let rd = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let cg = unified_path(&rd(&format!("/proc/{pid}/cgroup"))?).ok_or("no cgroup v2 (0::) line; cgroup v1 host?")?;
    let base = format!("/sys/fs/cgroup{cg}");
    let cpu = rd(&format!("{base}/cpu.stat"))?;
    let mem_cur: u64 = rd(&format!("{base}/memory.current"))?.trim().parse().map_err(|e| format!("memory.current: {e}"))?;
    let mstat = rd(&format!("{base}/memory.stat")).unwrap_or_default();
    let inactive = kv(&mstat, "inactive_file").unwrap_or(0);
    let mmax = rd(&format!("{base}/memory.max")).ok().and_then(|s| s.trim().parse().ok());
    let events = rd(&format!("{base}/memory.events")).unwrap_or_default();
    let (r, w) = io_totals(&rd(&format!("{base}/io.stat")).unwrap_or_default());
    let pids = rd(&format!("{base}/pids.current")).ok().and_then(|s| s.trim().parse().ok());
    let (net_rx, net_tx, net_error) = match rd(&format!("/proc/{pid}/net/dev")) {
        Ok(t) => {
            let (a, b) = net_totals(&t);
            (Some(a), Some(b), None)
        }
        Err(e) => (None, None, Some(e)),
    };
    Ok(Sample {
        cgroup: cg,
        cpu_usage_usec: kv(&cpu, "usage_usec").ok_or("cpu.stat: no usage_usec")?,
        memory_current: mem_cur,
        memory_used: mem_cur.saturating_sub(inactive),
        memory_max: mmax,
        oom_kill: kv(&events, "oom_kill").unwrap_or(0),
        io_rbytes: r,
        io_wbytes: w,
        net_rx_bytes: net_rx,
        net_tx_bytes: net_tx,
        net_error,
        pids_current: pids,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn sample(_pid: i64) -> Result<Sample, String> {
    Err("cgroup v2 metrics are Linux-only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_files() {
        assert_eq!(kv("usage_usec 1234\nuser_usec 1000\n", "usage_usec"), Some(1234));
        assert_eq!(kv("low 0\noom 1\noom_kill 2\n", "oom_kill"), Some(2));
        assert_eq!(kv("oom_kill_x 2\n", "oom_kill"), None);
        assert_eq!(io_totals("8:0 rbytes=100 wbytes=5 rios=1\n8:16 rbytes=1 wbytes=2\n"), (101, 7));
        let dev = "Inter-|   Receive\n face |bytes\n    lo: 50 1 0 0 0 0 0 0 50 1 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 200 3 0 0 0 0 0 0\n";
        assert_eq!(net_totals(dev), (1000, 200));
        assert_eq!(unified_path("0::/system.slice/docker-ab.scope\n").as_deref(), Some("/system.slice/docker-ab.scope"));
    }
}
