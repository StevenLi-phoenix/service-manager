//! Process inspection without spawning `ps`: the `Processes` command (top-N, architecture §6.4)
//! and per-service process-tree usage on macOS (§6.3).

use std::collections::HashMap;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct ProcInfo {
    pub pid: i32,
    pub name: String,
    pub ppid: Option<i32>,
    pub uid: Option<u32>,
    /// Share of one core over the sampling window (None: not visible to us).
    pub cpu: Option<f64>,
    /// macOS phys_footprint, Linux RSS.
    pub memory_bytes: Option<u64>,
    pub start_ms: Option<i64>,
    pub state: String,
}

/// Cumulative usage of one process.
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub cpu_ns: u64,
    pub mem: u64,
    pub disk_read: u64,
    pub disk_write: u64,
}

#[cfg(target_os = "macos")]
pub mod sys {
    use super::{ProcInfo, Usage};
    use std::sync::OnceLock;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    /// rusage_info times are Mach absolute-time ticks (125/3 ns on Apple silicon).
    fn ticks_to_ns(t: u64) -> u64 {
        static TB: OnceLock<(u64, u64)> = OnceLock::new();
        let (n, d) = *TB.get_or_init(|| {
            let mut tb = Timebase { numer: 0, denom: 0 };
            if unsafe { mach_timebase_info(&mut tb) } != 0 || tb.denom == 0 {
                return (1, 1);
            }
            (tb.numer as u64, tb.denom as u64)
        });
        ((t as u128 * n as u128) / d as u128) as u64
    }

    pub fn all_pids() -> Vec<i32> {
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if n <= 0 {
            return vec![];
        }
        let mut buf = vec![0i32; n as usize + 64];
        let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, (buf.len() * 4) as i32) };
        if got <= 0 {
            return vec![];
        }
        buf.truncate(got as usize);
        buf.retain(|p| *p > 0);
        buf
    }

    /// Direct children (proc_listchildpids returns a count of pids, not bytes).
    pub fn children(pid: i32) -> Vec<i32> {
        let mut buf = vec![0i32; 256];
        loop {
            let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr() as *mut libc::c_void, (buf.len() * 4) as i32) };
            if n <= 0 {
                return vec![];
            }
            if (n as usize) < buf.len() || buf.len() >= 16384 {
                buf.truncate((n as usize).min(buf.len()));
                buf.retain(|p| *p > 0);
                return buf;
            }
            buf.resize(buf.len() * 4, 0);
        }
    }

    pub fn usage(pid: i32) -> Option<Usage> {
        let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut ri as *mut _ as *mut libc::rusage_info_t) };
        (rc == 0).then(|| Usage {
            cpu_ns: ticks_to_ns(ri.ri_user_time + ri.ri_system_time),
            mem: ri.ri_phys_footprint,
            disk_read: ri.ri_diskio_bytesread,
            disk_write: ri.ri_diskio_byteswritten,
        })
    }

    fn cstr(b: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = b.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn info(pid: i32) -> ProcInfo {
        let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut bi as *mut _ as *mut libc::c_void, size) };
        if n == size {
            let name = if bi.pbi_name[0] != 0 { cstr(&bi.pbi_name) } else { cstr(&bi.pbi_comm) };
            let state = match bi.pbi_status {
                1 => "idle",
                2 => "running",
                3 => "sleeping",
                4 => "stopped",
                5 => "zombie",
                _ => "unknown",
            };
            return ProcInfo {
                pid,
                name,
                ppid: Some(bi.pbi_ppid as i32),
                uid: Some(bi.pbi_uid),
                cpu: None,
                memory_bytes: None,
                start_ms: Some((bi.pbi_start_tvsec * 1000 + bi.pbi_start_tvusec / 1000) as i64),
                state: state.into(),
            };
        }
        // Other users' processes: only the name is visible.
        let mut buf = [0u8; 256];
        let l = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
        let name = if l > 0 { String::from_utf8_lossy(&buf[..l as usize]).into_owned() } else { String::new() };
        ProcInfo { pid, name, ppid: None, uid: None, cpu: None, memory_bytes: None, start_ms: None, state: "unknown".into() }
    }

    /// `root` and all its descendants (bounded).
    pub fn tree(root: i32) -> Vec<i32> {
        let mut out = vec![root];
        let mut i = 0;
        while i < out.len() && out.len() < 4096 {
            let kids = children(out[i]);
            out.extend(kids);
            i += 1;
        }
        out
    }
}

#[cfg(target_os = "linux")]
pub mod sys {
    use super::{ProcInfo, Usage};
    use std::os::unix::fs::MetadataExt;
    use std::sync::OnceLock;

    fn clk_tck() -> u64 {
        static T: OnceLock<u64> = OnceLock::new();
        *T.get_or_init(|| (unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).max(1) as u64)
    }
    fn page() -> u64 {
        static P: OnceLock<u64> = OnceLock::new();
        *P.get_or_init(|| (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as u64)
    }
    fn btime_ms() -> i64 {
        static B: OnceLock<i64> = OnceLock::new();
        *B.get_or_init(|| {
            std::fs::read_to_string("/proc/stat")
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse::<i64>().ok()))
                .unwrap_or(0)
                * 1000
        })
    }

    pub fn all_pids() -> Vec<i32> {
        let Ok(d) = std::fs::read_dir("/proc") else { return vec![] };
        d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()).collect()
    }

    struct Stat {
        name: String,
        state: char,
        ppid: i32,
        cpu_ticks: u64,
        start_ticks: u64,
        rss_pages: u64,
    }

    fn stat(pid: i32) -> Option<Stat> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let open = s.find('(')?;
        let close = s.rfind(')')?;
        let name = s.get(open + 1..close)?.to_string();
        let f: Vec<&str> = s.get(close + 2..)?.split_whitespace().collect();
        Some(Stat {
            name,
            state: f.first()?.chars().next()?,
            ppid: f.get(1)?.parse().ok()?,
            cpu_ticks: f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?,
            start_ticks: f.get(19)?.parse().ok()?,
            rss_pages: f.get(21)?.parse().ok()?,
        })
    }

    pub fn usage(pid: i32) -> Option<Usage> {
        let s = stat(pid)?;
        Some(Usage { cpu_ns: s.cpu_ticks * 1_000_000_000 / clk_tck(), mem: s.rss_pages * page(), disk_read: 0, disk_write: 0 })
    }

    pub fn info(pid: i32) -> ProcInfo {
        let uid = std::fs::metadata(format!("/proc/{pid}")).ok().map(|m| m.uid());
        match stat(pid) {
            Some(s) => ProcInfo {
                pid,
                name: s.name,
                ppid: Some(s.ppid),
                uid,
                cpu: None,
                memory_bytes: Some(s.rss_pages * page()),
                start_ms: Some(btime_ms() + (s.start_ticks * 1000 / clk_tck()) as i64),
                state: match s.state {
                    'R' => "running",
                    'S' | 'D' | 'I' => "sleeping",
                    'T' | 't' => "stopped",
                    'Z' => "zombie",
                    _ => "unknown",
                }
                .into(),
            },
            None => ProcInfo { pid, name: String::new(), ppid: None, uid, cpu: None, memory_bytes: None, start_ms: None, state: "unknown".into() },
        }
    }
}

/// Top `limit` processes by `sort` (`cpu` or `memory`), CPU measured over `window`.
pub async fn top(sort: &str, limit: usize, window: std::time::Duration) -> Result<Vec<ProcInfo>, String> {
    if sort != "cpu" && sort != "memory" {
        return Err(format!("sort must be cpu or memory, not {sort:?}"));
    }
    let limit = limit.clamp(1, 500);
    let first: HashMap<i32, Usage> = sys::all_pids().into_iter().filter_map(|p| Some((p, sys::usage(p)?))).collect();
    let t0 = std::time::Instant::now();
    tokio::time::sleep(window).await;
    let secs = t0.elapsed().as_secs_f64().max(0.001);
    let mut out: Vec<ProcInfo> = sys::all_pids()
        .into_iter()
        .map(|pid| {
            let mut info = sys::info(pid);
            if let Some(u) = sys::usage(pid) {
                info.memory_bytes = Some(u.mem);
                if let Some(a) = first.get(&pid) {
                    info.cpu = Some(u.cpu_ns.saturating_sub(a.cpu_ns) as f64 / 1e9 / secs);
                }
            }
            info
        })
        .collect();
    let key = |p: &ProcInfo| -> f64 {
        match sort {
            "cpu" => p.cpu.unwrap_or(-1.0),
            _ => p.memory_bytes.map(|m| m as f64).unwrap_or(-1.0),
        }
    };
    out.sort_by(|a, b| key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(limit);
    Ok(out)
}

/// Summed usage of a process tree rooted at `root` (macOS launchd services).
#[cfg(target_os = "macos")]
pub fn tree_usage(root: i32) -> Option<(Usage, usize)> {
    let pids = sys::tree(root);
    let mut tot = Usage::default();
    let mut n = 0;
    for p in pids {
        if let Some(u) = sys::usage(p) {
            tot.cpu_ns += u.cpu_ns;
            tot.mem += u.mem;
            tot.disk_read += u.disk_read;
            tot.disk_write += u.disk_write;
            n += 1;
        }
    }
    (n > 0).then_some((tot, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn top_includes_self() {
        let me = std::process::id() as i32;
        let v = top("memory", 500, std::time::Duration::from_millis(50)).await.unwrap();
        assert!(!v.is_empty());
        let all = sys::all_pids();
        assert!(all.contains(&me));
        let i = sys::info(me);
        assert!(i.start_ms.unwrap() > 1_600_000_000_000);
        assert!(sys::usage(me).unwrap().mem > 0);
        assert!(top("bogus", 1, std::time::Duration::ZERO).await.is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tree_sums_children() {
        let mut c = std::process::Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let me = std::process::id() as i32;
        assert!(sys::children(me).contains(&(c.id() as i32)));
        let (_, n) = tree_usage(me).unwrap();
        assert!(n >= 2);
        let _ = c.kill();
        let _ = c.wait();
    }
}
