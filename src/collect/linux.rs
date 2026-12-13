//! Linux / OpenWrt node collector: procfs and sysfs only, works as a non-root user.
//! Sources: docs/research/linux.md §7.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;

use super::{Capability, Collector, FrameBuilder, Kind, SelfStats, available, unavailable};

/// Debug timing of one collector section (`SERVICE_MANAGER_LOG=debug`).
struct Lap(std::time::Instant);
impl Lap {
    fn mark(&mut self, what: &str) {
        if crate::util::enabled(crate::util::DEBUG) {
            crate::log!(crate::util::DEBUG, "collect", "{what}: {} us", self.0.elapsed().as_micros());
        }
        self.0 = std::time::Instant::now();
    }
}

fn read(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// `Key:   123 kB` lines of /proc/meminfo, in bytes.
fn meminfo(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let rest = l.strip_prefix(key)?.strip_prefix(':')?;
        let mut it = rest.split_whitespace();
        let v: u64 = it.next()?.parse().ok()?;
        Some(if it.next() == Some("kB") { v * 1024 } else { v })
    })
}

/// `key value` lines (/proc/vmstat).
fn kv(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == key).then(|| it.next()?.parse().ok())?
    })
}

/// `avg60=1.23` from a /proc/pressure line starting with `some` or `full`.
fn psi(text: &str, kind: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with(kind))?;
    line.split_whitespace()
        .find_map(|f| f.strip_prefix("avg60="))
        .and_then(|v| v.parse::<f64>().ok())
        .map(|p| p / 100.0)
}

/// Per-cpu (busy, total) jiffies from /proc/stat; index 0 is the aggregate line.
fn cpu_jiffies(stat: &str) -> Vec<(u64, u64)> {
    stat.lines()
        .filter(|l| l.starts_with("cpu"))
        .map(|l| {
            let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            // user nice system idle iowait irq softirq steal (guest is already in user)
            let total: u64 = v.iter().take(8).sum();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            (total.saturating_sub(idle), total)
        })
        .collect()
}

struct DiskStat {
    dev: String,
    read_bytes: u64,
    write_bytes: u64,
    ops: u64,
}

/// Whole disks only (partitions, loop, ram, zram and device-mapper are skipped).
fn diskstats(text: &str) -> Vec<DiskStat> {
    const KEEP: &[&str] = &["sd", "vd", "xvd", "nvme", "mmcblk", "hd"];
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 {
                return None;
            }
            let dev = f[2];
            // eMMC boot and RPMB areas are not data disks.
            if dev.starts_with("mmcblk") && (dev.contains("boot") || dev.contains("rpmb")) {
                return None;
            }
            if !KEEP.iter().any(|p| dev.starts_with(p)) || !std::path::Path::new(&format!("/sys/block/{dev}")).exists() {
                return None;
            }
            let n = |i: usize| f[i].parse::<u64>().ok();
            Some(DiskStat {
                dev: dev.to_string(),
                read_bytes: n(5)? * 512,
                write_bytes: n(9)? * 512,
                ops: n(3)? + n(7)?,
            })
        })
        .collect()
}

struct NetStat {
    iface: String,
    rx: u64,
    tx: u64,
    errors: u64,
}

fn netdev(text: &str) -> Vec<NetStat> {
    const SKIP: &[&str] = &["lo", "veth", "docker", "virbr", "dummy", "sit", "ip6tnl", "teql", "ifb", "gre", "erspan"];
    text.lines()
        .skip(2)
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let name = name.trim();
            if SKIP.iter().any(|p| name.starts_with(p)) || is_docker_bridge(name) {
                return None;
            }
            let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            if v.len() < 16 || (v[0] == 0 && v[8] == 0) {
                return None;
            }
            Some(NetStat { iface: name.to_string(), rx: v[0], tx: v[8], errors: v[2] + v[10] })
        })
        .collect()
}

/// Docker's user-defined networks are `br-<12 hex>`; OpenWrt's `br-lan` is a real LAN.
fn is_docker_bridge(name: &str) -> bool {
    name.strip_prefix("br-").is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn iface_up(name: &str) -> f64 {
    // IFF_UP from the flags file; operstate is "unknown" for tun devices such as tailscale0.
    read(&format!("/sys/class/net/{name}/flags"))
        .and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
        .map(|f| if f & 1 != 0 { 1.0 } else { 0.0 })
        .unwrap_or(f64::NAN)
}

struct Fs {
    mount: String,
    size: u64,
    used: u64,
    avail: u64,
}

/// Real filesystems from mountinfo, one per device, skipping container and runtime paths.
fn filesystems(mountinfo: &str) -> Vec<Fs> {
    const TYPES: &[&str] = &["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "vfat", "exfat", "zfs", "jffs2", "ubifs", "squashfs", "overlay"];
    const SKIP_PREFIX: &[&str] = &["/proc", "/sys", "/dev", "/run", "/var/lib/docker", "/snap", "/boot/efi", "/rom"];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for l in mountinfo.lines() {
        // id parent major:minor root mountpoint options ... - fstype source superopts
        let Some((left, right)) = l.split_once(" - ") else { continue };
        let lf: Vec<&str> = left.split_whitespace().collect();
        let rf: Vec<&str> = right.split_whitespace().collect();
        if lf.len() < 5 || rf.is_empty() {
            continue;
        }
        let (devno, mount, fstype) = (lf[2], unescape(lf[4]), rf[0]);
        if !TYPES.contains(&fstype) || fstype == "squashfs" {
            continue;
        }
        // OpenWrt's root is an overlay on top of squashfs; elsewhere overlay means containers.
        if fstype == "overlay" && mount != "/" {
            continue;
        }
        if SKIP_PREFIX.iter().any(|p| mount == *p || mount.starts_with(&format!("{p}/"))) {
            continue;
        }
        if !seen.insert(devno.to_string()) {
            continue;
        }
        let Ok(c) = CString::new(mount.as_bytes()) else { continue };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 {
            continue;
        }
        let fr = st.f_frsize as u64;
        out.push(Fs {
            mount,
            size: st.f_blocks as u64 * fr,
            used: (st.f_blocks as u64 - st.f_bfree as u64) * fr,
            avail: st.f_bavail as u64 * fr,
        });
    }
    out
}

/// mountinfo escapes space, tab, newline and backslash as octal.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (sensor label, file) for hwmon inputs, or thermal zones when there is no hwmon.
/// Resolved once; reading a file per tick is cheap, walking sysfs is not (3 ms on the N1).
fn temperature_sensors() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(dir) = fs::read_dir("/sys/class/hwmon") {
        let mut hw: Vec<_> = dir.flatten().map(|h| h.path()).collect();
        hw.sort();
        for p in hw {
            let chip = read(&format!("{}/name", p.display())).unwrap_or_default().trim().to_string();
            let Ok(files) = fs::read_dir(&p) else { continue };
            let mut inputs: Vec<String> = files
                .flatten()
                .filter_map(|f| f.file_name().into_string().ok())
                .filter(|n| n.starts_with("temp") && n.ends_with("_input"))
                .collect();
            inputs.sort();
            for f in inputs {
                let idx = f.trim_end_matches("_input");
                let label = read(&format!("{}/{idx}_label", p.display()))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| idx.to_string());
                out.push((format!("{chip}/{label}"), format!("{}/{f}", p.display())));
            }
        }
    }
    if out.is_empty() {
        if let Ok(dir) = fs::read_dir("/sys/class/thermal") {
            let mut zones: Vec<_> = dir.flatten().map(|z| z.path()).filter(|p| p.to_string_lossy().contains("thermal_zone")).collect();
            zones.sort();
            for z in zones {
                let ty = read(&format!("{}/type", z.display())).unwrap_or_default().trim().to_string();
                out.push((ty, format!("{}/temp", z.display())));
            }
        }
    }
    // Keep only sensors that read now.
    out.retain(|(_, f)| read(f).is_some_and(|s| s.trim().parse::<f64>().is_ok()));
    out.truncate(16);
    out
}

fn read_milli(path: &str) -> f64 {
    read(path).and_then(|s| s.trim().parse::<f64>().ok()).map(|v| v / 1000.0).unwrap_or(f64::NAN)
}

/// scaling_cur_freq files, one per cpu.
fn cpufreq_files() -> Vec<String> {
    let Ok(dir) = fs::read_dir("/sys/devices/system/cpu") else { return vec![] };
    let mut out: Vec<String> = dir
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.len() > 3 && n.starts_with("cpu") && n[3..].bytes().all(|b| b.is_ascii_digit()))
        .map(|n| format!("/sys/devices/system/cpu/{n}/cpufreq/scaling_cur_freq"))
        .filter(|f| read(f).is_some())
        .collect();
    out.sort();
    out
}

fn cpu_frequency_hz(files: &[String]) -> f64 {
    let v: Vec<f64> = files.iter().map(|f| read_milli(f) * 1e6).filter(|x| !x.is_nan()).collect();
    if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 }
}

fn physical_cores() -> Option<u64> {
    let dir = fs::read_dir("/sys/devices/system/cpu").ok()?;
    let mut set = HashSet::new();
    for e in dir.flatten() {
        let name = e.file_name().into_string().unwrap_or_default();
        if !name.starts_with("cpu") || name.len() == 3 || !name[3..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let t = format!("/sys/devices/system/cpu/{name}/topology");
        let core = read(&format!("{t}/core_id"))?;
        let pkg = read(&format!("{t}/physical_package_id")).unwrap_or_default();
        set.insert((pkg.trim().to_string(), core.trim().to_string()));
    }
    (!set.is_empty()).then_some(set.len() as u64)
}

fn process_count() -> Option<u64> {
    let n = fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())))
        .count();
    Some(n as u64)
}

/// Slow series (architecture §6.2 "60 s"): refreshed every `SLOW_EVERY` ticks, and the
/// latest reading is repeated in the frames between refreshes.
const SLOW_EVERY: u32 = 6;

#[derive(Default)]
struct Slow {
    temps: Vec<(String, f64)>,
    freq: f64,
    fs: Vec<Fs>,
    nproc: f64,
}

pub struct LinuxCollector {
    boot: u64,
    page: u64,
    prev_cpu: Option<Vec<(u64, u64)>>,
    physical: Option<u64>,
    has_psi: bool,
    sensors: Vec<(String, String)>,
    freq_files: Vec<String>,
    tick: u32,
    slow: Slow,
    me: SelfStats,
}

impl LinuxCollector {
    pub fn new() -> Self {
        let boot = read("/proc/stat").and_then(|s| kv(&s, "btime")).unwrap_or(0);
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        LinuxCollector {
            boot,
            page,
            prev_cpu: None,
            physical: physical_cores(),
            has_psi: std::path::Path::new("/proc/pressure/memory").exists(),
            sensors: temperature_sensors(),
            freq_files: cpufreq_files(),
            tick: 0,
            slow: Slow::default(),
            me: SelfStats::default(),
        }
    }
}

impl Collector for LinuxCollector {
    fn boot_time(&self) -> u64 {
        self.boot
    }

    fn collect(&mut self, b: &mut FrameBuilder<'_>) {
        let t0 = std::time::Instant::now();
        let mut lap = Lap(t0);
        let nan = f64::NAN;
        if self.tick % SLOW_EVERY == 0 {
            self.slow = Slow {
                temps: self.sensors.iter().map(|(l, f)| (l.clone(), read_milli(f))).collect(),
                freq: cpu_frequency_hz(&self.freq_files),
                fs: filesystems(&read("/proc/self/mountinfo").unwrap_or_default()),
                nproc: process_count().map(|n| n as f64).unwrap_or(nan),
            };
            lap.mark("slow refresh");
        }
        self.tick = self.tick.wrapping_add(1);

        // CPU.
        let stat = read("/proc/stat").unwrap_or_default();
        let cur = cpu_jiffies(&stat);
        let util = |i: usize| -> f64 {
            match (&self.prev_cpu, cur.get(i)) {
                (Some(p), Some(c)) if p.len() == cur.len() => {
                    let (db, dt) = (c.0.saturating_sub(p[i].0), c.1.saturating_sub(p[i].1));
                    if dt > 0 { db as f64 / dt as f64 } else { nan }
                }
                _ => nan,
            }
        };
        b.gauge("node.cpu.utilization", &[], "ratio", util(0));
        let ncores = cur.len().saturating_sub(1);
        for i in 0..ncores {
            b.gauge("node.cpu.core.utilization", &[("core", &i.to_string())], "ratio", util(i + 1));
        }
        self.prev_cpu = Some(cur);
        b.push("node.cpu.logical", &[], "1", Kind::Info, if ncores > 0 { ncores as f64 } else { nan });
        b.push("node.cpu.physical", &[], "1", Kind::Info, self.physical.map(|x| x as f64).unwrap_or(nan));
        if !self.freq_files.is_empty() {
            b.gauge("node.cpu.frequency_hz", &[], "Hz", self.slow.freq);
        }

        lap.mark("cpu");
        let la: Vec<f64> = read("/proc/loadavg")
            .map(|s| s.split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect())
            .unwrap_or_default();
        b.gauge("node.load.1m", &[], "1", la.first().copied().unwrap_or(nan));
        b.gauge("node.load.5m", &[], "1", la.get(1).copied().unwrap_or(nan));
        b.gauge("node.load.15m", &[], "1", la.get(2).copied().unwrap_or(nan));

        lap.mark("load");
        // Memory.
        let mi = read("/proc/meminfo").unwrap_or_default();
        let m = |k| meminfo(&mi, k).map(|v| v as f64).unwrap_or(nan);
        let (total, availb) = (m("MemTotal"), m("MemAvailable"));
        b.push("node.memory.total_bytes", &[], "bytes", Kind::Info, total);
        b.gauge("node.memory.used_bytes", &[], "bytes", total - availb);
        b.gauge("node.memory.available_bytes", &[], "bytes", availb);
        b.gauge("node.memory.cached_bytes", &[], "bytes", m("Cached"));
        b.gauge("node.memory.reclaimable_bytes", &[], "bytes", m("SReclaimable"));
        if self.has_psi {
            let p = read("/proc/pressure/memory").unwrap_or_default();
            b.gauge("node.memory.psi.some_avg60", &[], "ratio", psi(&p, "some").unwrap_or(nan));
            b.gauge("node.memory.psi.full_avg60", &[], "ratio", psi(&p, "full").unwrap_or(nan));
        }
        let (st, sf) = (m("SwapTotal"), m("SwapFree"));
        b.gauge("node.swap.total_bytes", &[], "bytes", st);
        b.gauge("node.swap.used_bytes", &[], "bytes", st - sf);
        let vm = read("/proc/vmstat").unwrap_or_default();
        b.counter("node.swap.in_bytes_rate", &[], "bytes/s", kv(&vm, "pswpin").map(|p| p * self.page));
        b.counter("node.swap.out_bytes_rate", &[], "bytes/s", kv(&vm, "pswpout").map(|p| p * self.page));
        b.counter("node.oom_kill_rate", &[], "1/s", kv(&vm, "oom_kill"));

        lap.mark("memory");
        // Filesystems.
        for fs in &self.slow.fs {
            let l = [("mount", fs.mount.as_str())];
            b.gauge("node.fs.size_bytes", &l, "bytes", fs.size as f64);
            b.gauge("node.fs.used_bytes", &l, "bytes", fs.used as f64);
            b.gauge("node.fs.avail_bytes", &l, "bytes", fs.avail as f64);
        }

        lap.mark("filesystems");
        // Disks.
        for d in diskstats(&read("/proc/diskstats").unwrap_or_default()) {
            let l = [("device", d.dev.as_str())];
            b.counter("node.disk.read_bytes_rate", &l, "bytes/s", Some(d.read_bytes));
            b.counter("node.disk.write_bytes_rate", &l, "bytes/s", Some(d.write_bytes));
            b.counter("node.disk.ops_rate", &l, "ops/s", Some(d.ops));
        }

        lap.mark("disks");
        // Network.
        for n in netdev(&read("/proc/net/dev").unwrap_or_default()) {
            let l = [("iface", n.iface.as_str())];
            b.counter("node.net.rx_bytes_rate", &l, "bytes/s", Some(n.rx));
            b.counter("node.net.tx_bytes_rate", &l, "bytes/s", Some(n.tx));
            b.counter("node.net.errors_rate", &l, "1/s", Some(n.errors));
            b.gauge("node.net.up", &l, "bool", iface_up(&n.iface));
        }

        lap.mark("network");
        // Temperatures.
        for (sensor, c) in &self.slow.temps {
            b.gauge("node.temperature.celsius", &[("sensor", sensor)], "Cel", *c);
        }

        lap.mark("temperatures");
        // Uptime, boot, processes.
        let up = read("/proc/uptime").and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok());
        b.gauge("node.uptime_seconds", &[], "s", up.unwrap_or(nan));
        b.push("node.boot_time", &[], "s", Kind::Info, if self.boot > 0 { self.boot as f64 } else { nan });
        b.gauge("node.process.count", &[], "1", self.slow.nproc);

        lap.mark("uptime+processes");
        self.me.push(b);
        self.me.tick_done(t0);
    }

    fn capabilities(&self) -> Vec<Capability> {
        let mut c = vec![
            available("node.cpu.utilization"),
            available("node.memory.available_bytes"),
            unavailable("node.memory.pressure", "macOS-only state; Linux reports node.memory.psi.*"),
            unavailable("node.disk.health", "smartctl needs root or the disk group"),
            unavailable("node.tailscale.online", "collected by the tailscale source (Phase 1)"),
            unavailable("node.gpu.utilization", "GPU sources are per vendor (AMD sysfs, NVIDIA nvidia-smi), Phase 1"),
        ];
        if !self.has_psi {
            c.push(unavailable("node.memory.psi", "/proc/pressure/memory missing (kernel without CONFIG_PSI or psi=0)"));
        }
        if self.sensors.is_empty() {
            c.push(unavailable("node.temperature.celsius", "no hwmon or thermal zone readable"));
        }
        if self.freq_files.is_empty() {
            c.push(unavailable("node.cpu.frequency_hz", "no cpufreq scaling_cur_freq"));
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers() {
        let mi = "MemTotal:       16000000 kB\nMemAvailable:    8000000 kB\nHugePages_Total: 0\n";
        assert_eq!(meminfo(mi, "MemTotal"), Some(16_000_000 * 1024));
        assert_eq!(meminfo(mi, "HugePages_Total"), Some(0));
        assert_eq!(meminfo(mi, "Mem"), None);
        assert_eq!(kv("pswpin 12\npswpout 34\n", "pswpout"), Some(34));
        let p = "some avg10=0.00 avg60=1.50 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.25 avg300=0.00 total=0\n";
        assert_eq!(psi(p, "some"), Some(0.015));
        assert_eq!(psi(p, "full"), Some(0.0025));
        let st = "cpu  10 0 10 70 10 0 0 0 0 0\ncpu0 5 0 5 35 5 0 0 0 0 0\n";
        assert_eq!(cpu_jiffies(st), vec![(20, 100), (10, 50)]);
        assert_eq!(unescape("/mnt/a\\040b"), "/mnt/a b");
        let nd = "Inter-|...\n face |...\n  eth0: 100 1 2 0 0 0 0 0 200 3 4 0 0 0 0 0\n    lo: 5 0 0 0 0 0 0 0 5 0 0 0 0 0 0 0\nbr-0123456789ab: 1 0 0 0 0 0 0 0 1 0 0 0 0 0 0 0\n";
        let n = netdev(nd);
        assert_eq!(n.len(), 1);
        assert_eq!((n[0].rx, n[0].tx, n[0].errors), (100, 200, 6));
        assert!(is_docker_bridge("br-0123456789ab") && !is_docker_bridge("br-lan"));
    }
}
