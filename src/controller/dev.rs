//! `service-manager dev ...`: developer commands used by the Phase 0 experiments.
//! They print JSON on stdout and are safe to run on production hosts (read-only unless
//! a path argument says otherwise).

use lexopt::prelude::*;

const USAGE: &str = "\
service-manager dev <command>

    wait-exit <pid>...          Block until each pid exits (kqueue NOTE_EXIT on macOS, pidfd on Linux);
                                prints one JSON line per exit with the wall-clock time
    footprint <pid>...          Print memory footprint (macOS phys_footprint / Linux RSS) per pid
    sim-storage [--db PATH] [--nodes 4] [--cols 150] [--days 30] [--interval-s 10]
                [--raw-days 7] [--m5-days 90] [--h1-days 730] [--frames-per-commit 1] [--queries 200]
                                Fast-forward frames into a fresh SQLite file (deleted first), with
                                rollups and retention; prints size, bytes written, query latency
    time-read <file>...         Average wall/CPU microseconds to read each file (100 reads)
    collect [--ticks N] [--interval-ms MS] [--print]
                                Run the node collector N times (default 30, every 10000 ms) and
                                print per-tick CPU time, wall time and RSS percentiles as JSON;
                                --print also prints the last frame and the capability list
    docker <sub> ...            Docker events / reconcile / cgroup experiments (`dev docker` for help)
";

pub fn main(p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    let cmd = match p.next()? {
        Some(Value(v)) => v.string()?,
        _ => {
            print!("{USAGE}");
            return Ok(2);
        }
    };
    match cmd.as_str() {
        "wait-exit" => {
            let pids = pids(p)?;
            wait_exit(&pids)
        }
        "footprint" => {
            for pid in pids(p)? {
                println!("{}", serde_json::json!({"pid": pid, "bytes": footprint(pid)}));
            }
            Ok(0)
        }
        "collect" => {
            let (mut ticks, mut interval_ms, mut print) = (30usize, 10_000u64, false);
            while let Some(a) = p.next()? {
                match a {
                    Long("ticks") => ticks = p.value()?.parse()?,
                    Long("interval-ms") => interval_ms = p.value()?.parse()?,
                    Long("print") => print = true,
                    other => return Err(other.unexpected()),
                }
            }
            bench_collect(ticks.max(1), interval_ms, print);
            Ok(0)
        }
        "sim-storage" => {
            let mut o = crate::store::sim::Opts {
                db: std::path::PathBuf::from("/tmp/service-manager-sim.db"),
                nodes: 4,
                cols: 150,
                days: 30,
                interval_s: 10,
                raw_days: 7,
                m5_days: 90,
                h1_days: 730,
                frames_per_commit: 1,
                queries: 200,
            };
            while let Some(a) = p.next()? {
                match a {
                    Long("db") => o.db = p.value()?.into(),
                    Long("nodes") => o.nodes = p.value()?.parse()?,
                    Long("cols") => o.cols = p.value()?.parse()?,
                    Long("days") => o.days = p.value()?.parse()?,
                    Long("interval-s") => o.interval_s = p.value()?.parse()?,
                    Long("raw-days") => o.raw_days = p.value()?.parse()?,
                    Long("m5-days") => o.m5_days = p.value()?.parse()?,
                    Long("h1-days") => o.h1_days = p.value()?.parse()?,
                    Long("frames-per-commit") => o.frames_per_commit = p.value()?.parse()?,
                    Long("queries") => o.queries = p.value()?.parse()?,
                    other => return Err(other.unexpected()),
                }
            }
            match crate::store::sim::run(&o) {
                Ok(v) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    Ok(0)
                }
                Err(e) => Err(format!("sim-storage: {e}").into()),
            }
        }
        "docker" => crate::runtime::dev::main(p),
        "time-read" => {
            // Average cost of reading each file (procfs generation is per-kernel).
            while let Some(a) = p.next()? {
                let Value(v) = a else { return Err(a.unexpected()) };
                let path = v.string()?;
                let c0 = crate::util::self_cpu_us();
                let t0 = std::time::Instant::now();
                let mut n = 0;
                for _ in 0..100 {
                    n = std::fs::read(&path).map(|b| b.len()).unwrap_or(0);
                }
                println!(
                    "{}",
                    serde_json::json!({"path": path, "bytes": n, "wall_us": t0.elapsed().as_micros() as u64 / 100, "cpu_us": (crate::util::self_cpu_us() - c0) / 100})
                );
            }
            Ok(0)
        }
        other => Err(format!("unknown dev command {other:?}").into()),
    }
}

fn pids(p: &mut lexopt::Parser) -> Result<Vec<i32>, lexopt::Error> {
    let mut out = vec![];
    while let Some(a) = p.next()? {
        match a {
            Value(v) => out.push(v.parse()?),
            other => return Err(other.unexpected()),
        }
    }
    if out.is_empty() {
        return Err("need at least one pid".into());
    }
    Ok(out)
}

fn footprint(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        crate::collect::macos::pid_footprint(pid)
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/status")).ok().and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        })
    }
}

#[cfg(target_os = "macos")]
fn wait_exit(pids: &[i32]) -> Result<i32, lexopt::Error> {
    use crate::util::{now_ms, rfc3339};
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(format!("kqueue: {}", std::io::Error::last_os_error()).into());
    }
    let mut pending = 0;
    for &pid in pids {
        let ev = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let rc = unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            println!("{}", serde_json::json!({"pid": pid, "error": e.to_string(), "time": rfc3339(now_ms())}));
        } else {
            pending += 1;
        }
    }
    while pending > 0 {
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        let n = unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut out, 1, std::ptr::null()) };
        if n <= 0 {
            continue;
        }
        pending -= 1;
        // With NOTE_EXITSTATUS, `data` carries the wait(2) status (only visible to the parent
        // or same-uid processes; launchd children report it too).
        let status = { out.data } as i32;
        let ident = { out.ident };
        let (code, signal) = if libc::WIFEXITED(status) {
            (Some(libc::WEXITSTATUS(status)), None)
        } else if libc::WIFSIGNALED(status) {
            (None, Some(libc::WTERMSIG(status)))
        } else {
            (None, None)
        };
        println!(
            "{}",
            serde_json::json!({"pid": ident, "time": rfc3339(now_ms()), "raw_status": status, "exit_code": code, "signal": signal})
        );
    }
    Ok(0)
}

#[cfg(target_os = "linux")]
fn wait_exit(pids: &[i32]) -> Result<i32, lexopt::Error> {
    use crate::util::{now_ms, rfc3339};
    // pidfd_open + poll: readable when the process exits (no exit status for non-children).
    let mut fds = vec![];
    for &pid in pids {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            println!("{}", serde_json::json!({"pid": pid, "error": e.to_string(), "time": rfc3339(now_ms())}));
            continue;
        }
        fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    }
    let mut map: Vec<i32> = pids.to_vec();
    while !fds.is_empty() {
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        let mut i = 0;
        while i < fds.len() {
            if fds[i].revents != 0 {
                println!("{}", serde_json::json!({"pid": map[i], "time": rfc3339(now_ms())}));
                unsafe { libc::close(fds[i].fd) };
                fds.remove(i);
                map.remove(i);
            } else {
                i += 1;
            }
        }
    }
    Ok(0)
}

/// Phase 0 experiment 3: cost of one collection tick on this node.
fn bench_collect(ticks: usize, interval_ms: u64, print: bool) {
    use crate::collect::{collect_once, node_collector, Rates};
    use crate::util::{self_cpu_us, self_mem_bytes};
    let rss_start = self_mem_bytes();
    let mut c = node_collector();
    let mut rates = Rates::default();
    let (mut cpu, mut wall) = (Vec::with_capacity(ticks), Vec::with_capacity(ticks));
    let mut last = None;
    for i in 0..ticks {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(interval_ms));
        }
        let c0 = self_cpu_us();
        let t0 = std::time::Instant::now();
        let f = collect_once(c.as_mut(), &mut rates);
        wall.push(t0.elapsed().as_micros() as u64);
        cpu.push(self_cpu_us() - c0);
        last = Some(f);
    }
    let f = last.unwrap_or_default();
    let nan = f.values.iter().filter(|v| v.is_nan()).count();
    let pct = |v: &mut Vec<u64>, q: f64| {
        v.sort_unstable();
        v[((v.len() - 1) as f64 * q).round() as usize]
    };
    let summary = serde_json::json!({
        "target": crate::cli::target(),
        "ticks": ticks,
        "interval_ms": interval_ms,
        "series": f.columns.len(),
        "nan_in_last_frame": nan,
        "dropped": f.dropped,
        "tick_cpu_us": {"p50": pct(&mut cpu, 0.5), "p99": pct(&mut cpu, 0.99), "max": pct(&mut cpu, 1.0)},
        "tick_wall_us": {"p50": pct(&mut wall, 0.5), "p99": pct(&mut wall, 0.99), "max": pct(&mut wall, 1.0)},
        "rss_bytes": {"start": rss_start, "end": self_mem_bytes()},
        "cpu_share_at_10s": pct(&mut cpu, 0.5) as f64 / 10_000_000.0,
    });
    if print {
        let cols: Vec<serde_json::Value> = f
            .columns
            .iter()
            .zip(&f.values)
            .map(|(c, v)| serde_json::json!({"series": c.key(), "unit": c.unit, "kind": c.kind, "value": if v.is_nan() { serde_json::Value::Null } else { serde_json::json!(v) }}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({"frame": cols, "capabilities": c.capabilities()})).unwrap_or_default());
    }
    println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
}
