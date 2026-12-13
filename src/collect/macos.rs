//! macOS node collector: Mach host statistics, sysctl, libproc, routing sockets and IOKit.
//! Everything here works as an ordinary user; nothing needs root or private frameworks.
//! Sources and permission checks: docs/research/macos.md.

#![allow(non_upper_case_globals, non_camel_case_types)]

use std::ffi::{CStr, CString, c_char, c_void};

use super::{Capability, Collector, FrameBuilder, Kind, Lap, SelfStats, available, unavailable};

// ---------------------------------------------------------------- per-process

/// `phys_footprint` of a process (Activity Monitor's "Memory"), via `proc_pid_rusage`.
pub fn pid_footprint(pid: i32) -> Option<u64> {
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut ri as *mut _ as *mut libc::rusage_info_t)
    };
    (rc == 0).then_some(ri.ri_phys_footprint)
}

// ---------------------------------------------------------------- sysctl helpers

fn sysctl_raw(name: &str, buf: &mut [u8]) -> Option<usize> {
    let c = CString::new(name).ok()?;
    let mut len = buf.len();
    let rc = unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(len)
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let mut b = [0u8; 8];
    match sysctl_raw(name, &mut b)? {
        8 => Some(u64::from_ne_bytes(b)),
        4 => Some(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as u64),
        _ => None,
    }
}

fn sysctl_struct<T: Copy>(name: &str) -> Option<T> {
    let mut v = std::mem::MaybeUninit::<T>::zeroed();
    let buf = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, std::mem::size_of::<T>()) };
    let n = sysctl_raw(name, buf)?;
    (n == std::mem::size_of::<T>()).then(|| unsafe { v.assume_init() })
}

// ---------------------------------------------------------------- CoreFoundation / IOKit

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFAllocatorRef = *const c_void;
type io_object_t = u32;
type io_iterator_t = u32;
type io_registry_entry_t = u32;

const kCFStringEncodingUTF8: u32 = 0x0800_0100;
const kCFNumberSInt64Type: i32 = 4;
const kCFNumberFloat64Type: i32 = 6;
const kIORegistryIterateRecursively: u32 = 1;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: CFAllocatorRef, s: *const c_char, enc: u32) -> CFStringRef;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, enc: u32) -> u8;
    fn CFDictionaryGetValue(d: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(n: CFTypeRef, ty: i32, out: *mut c_void) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFDictionaryRef;
    fn IOServiceGetMatchingServices(main: u32, matching: CFDictionaryRef, it: *mut io_iterator_t) -> i32;
    fn IOIteratorNext(it: io_iterator_t) -> io_object_t;
    fn IOObjectRelease(o: io_object_t) -> i32;
    fn IORegistryEntryCreateCFProperty(e: io_registry_entry_t, key: CFStringRef, alloc: CFAllocatorRef, opts: u32) -> CFTypeRef;
    fn IORegistryEntrySearchCFProperty(
        e: io_registry_entry_t,
        plane: *const c_char,
        key: CFStringRef,
        alloc: CFAllocatorRef,
        opts: u32,
    ) -> CFTypeRef;
}

/// Owned CF object, released on drop.
struct Cf(CFTypeRef);
impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

fn cfstr(s: &str) -> Cf {
    let c = CString::new(s).unwrap_or_default();
    Cf(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), kCFStringEncodingUTF8) })
}

fn cf_number(v: CFTypeRef) -> Option<f64> {
    if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
        return None;
    }
    let mut i: i64 = 0;
    if unsafe { CFNumberGetValue(v, kCFNumberSInt64Type, &mut i as *mut _ as *mut c_void) } != 0 {
        return Some(i as f64);
    }
    let mut f: f64 = 0.0;
    (unsafe { CFNumberGetValue(v, kCFNumberFloat64Type, &mut f as *mut _ as *mut c_void) } != 0).then_some(f)
}

fn cf_string(v: CFTypeRef) -> Option<String> {
    if v.is_null() || unsafe { CFGetTypeID(v) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0 as c_char; 128];
    (unsafe { CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, kCFStringEncodingUTF8) } != 0)
        .then(|| unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
}

fn dict_number(d: CFDictionaryRef, key: &str) -> Option<f64> {
    let k = cfstr(key);
    cf_number(unsafe { CFDictionaryGetValue(d, k.0) })
}

/// Calls `f(entry, property_dict)` for every service of `class` that has dictionary property `prop`.
fn for_each_service(class: &str, prop: &str, mut f: impl FnMut(io_registry_entry_t, CFDictionaryRef)) -> bool {
    let Ok(c) = CString::new(class) else { return false };
    let matching = unsafe { IOServiceMatching(c.as_ptr()) }; // consumed by GetMatchingServices
    if matching.is_null() {
        return false;
    }
    let mut it: io_iterator_t = 0;
    if unsafe { IOServiceGetMatchingServices(0, matching, &mut it) } != 0 {
        return false;
    }
    let key = cfstr(prop);
    loop {
        let e = unsafe { IOIteratorNext(it) };
        if e == 0 {
            break;
        }
        let v = Cf(unsafe { IORegistryEntryCreateCFProperty(e, key.0, std::ptr::null(), 0) });
        if !v.0.is_null() && unsafe { CFGetTypeID(v.0) == CFDictionaryGetTypeID() } {
            f(e, v.0);
        }
        unsafe { IOObjectRelease(e) };
    }
    unsafe { IOObjectRelease(it) };
    true
}

fn child_bsd_name(e: io_registry_entry_t) -> Option<String> {
    let key = cfstr("BSD Name");
    let plane = c"IOService";
    let v = Cf(unsafe {
        IORegistryEntrySearchCFProperty(e, plane.as_ptr(), key.0, std::ptr::null(), kIORegistryIterateRecursively)
    });
    cf_string(v.0)
}

// ---------------------------------------------------------------- Mach

unsafe extern "C" {
    static vm_page_size: libc::vm_size_t;
    fn mach_task_self() -> libc::mach_port_t;
    fn mach_host_self() -> libc::mach_port_t;
    fn vm_deallocate(task: libc::mach_port_t, addr: libc::vm_address_t, size: libc::vm_size_t) -> i32;
}

const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
const CPU_STATE_MAX: usize = 4; // user, system, idle, nice

fn per_core_ticks() -> Option<Vec<[u64; CPU_STATE_MAX]>> {
    let mut count: libc::natural_t = 0;
    let mut info: *mut libc::integer_t = std::ptr::null_mut();
    let mut info_count: libc::mach_msg_type_number_t = 0;
    let rc = unsafe {
        libc::host_processor_info(
            mach_host_self(),
            PROCESSOR_CPU_LOAD_INFO,
            &mut count,
            &mut info as *mut _ as *mut libc::processor_info_array_t,
            &mut info_count,
        )
    };
    if rc != 0 || info.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(info as *const u32, info_count as usize) };
    let out = slice
        .chunks_exact(CPU_STATE_MAX)
        .take(count as usize)
        .map(|c| [c[0] as u64, c[1] as u64, c[2] as u64, c[3] as u64])
        .collect();
    unsafe {
        vm_deallocate(mach_task_self(), info as libc::vm_address_t, info_count as libc::vm_size_t * 4);
    }
    Some(out)
}

fn vm_stats() -> Option<libc::vm_statistics64> {
    let mut v: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut n = libc::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        libc::host_statistics64(mach_host_self(), libc::HOST_VM_INFO64, &mut v as *mut _ as *mut i32, &mut n)
    };
    (rc == 0).then_some(v)
}

// ---------------------------------------------------------------- network (NET_RT_IFLIST2)

struct IfStat {
    index: u16,
    name: String,
    up: bool,
    ibytes: u64,
    obytes: u64,
    errors: u64,
    has_ipv4: bool,
}

/// One `NET_RT_IFLIST2` dump gives everything: `RTM_IFINFO2` carries the 64-bit
/// counters and (in the trailing `sockaddr_dl`) the name; `RTM_NEWADDR` messages carry
/// the addresses. `if_indextoname` / `getifaddrs` would re-query the kernel per
/// interface (7.5 ms per tick on mini).
fn interfaces() -> Option<Vec<IfStat>> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len = 0usize;
    unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 6, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
    }
    let mut buf = vec![0u8; len + 4096];
    len = buf.len();
    unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 6, buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
    }
    let buf = &buf[..len];
    let mut out: Vec<IfStat> = Vec::new();
    let mut off = 0usize;
    while off + std::mem::size_of::<libc::if_msghdr>() <= buf.len() {
        let hdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::if_msghdr) };
        let msglen = hdr.ifm_msglen as usize;
        if msglen == 0 || off + msglen > buf.len() {
            break;
        }
        let msg = &buf[off..off + msglen];
        match hdr.ifm_type as i32 {
            libc::RTM_IFINFO2 if msglen >= std::mem::size_of::<libc::if_msghdr2>() => {
                let h2 = unsafe { std::ptr::read_unaligned(msg.as_ptr() as *const libc::if_msghdr2) };
                let sa = &msg[std::mem::size_of::<libc::if_msghdr2>()..];
                // sockaddr_dl: len, family, index(2), type, nlen, alen, slen, data...
                let name = if sa.len() >= 8 && sa[1] as i32 == libc::AF_LINK {
                    let nlen = sa[5] as usize;
                    sa.get(8..8 + nlen).map(|n| String::from_utf8_lossy(n).into_owned())
                } else {
                    None
                };
                if let Some(name) = name {
                    let d = h2.ifm_data;
                    out.push(IfStat {
                        index: h2.ifm_index,
                        name,
                        up: h2.ifm_flags & libc::IFF_UP != 0,
                        ibytes: d.ifi_ibytes,
                        obytes: d.ifi_obytes,
                        errors: d.ifi_ierrors + d.ifi_oerrors,
                        has_ipv4: false,
                    });
                }
            }
            libc::RTM_NEWADDR if msglen >= std::mem::size_of::<libc::ifa_msghdr>() => {
                let ah = unsafe { std::ptr::read_unaligned(msg.as_ptr() as *const libc::ifa_msghdr) };
                if ifa_is_ipv4(ah.ifam_addrs, &msg[std::mem::size_of::<libc::ifa_msghdr>()..]) {
                    if let Some(i) = out.iter_mut().rev().find(|i| i.index == ah.ifam_index) {
                        i.has_ipv4 = true;
                    }
                }
            }
            _ => {}
        }
        off += msglen;
    }
    Some(out)
}

/// Walks the sockaddrs that follow an `ifa_msghdr` (one per bit in `addrs`, in bit
/// order, each padded to 4 bytes) and reports whether `RTA_IFA` is an IPv4 address.
fn ifa_is_ipv4(addrs: i32, mut sas: &[u8]) -> bool {
    for bit in 0..8 {
        if addrs & (1 << bit) == 0 {
            continue;
        }
        let sa_len = sas.first().copied().unwrap_or(0) as usize;
        if bit == 5 {
            // RTA_IFA
            return sas.get(1).is_some_and(|f| *f as i32 == libc::AF_INET);
        }
        let step = if sa_len == 0 { 4 } else { (sa_len + 3) & !3 };
        if step > sas.len() {
            return false;
        }
        sas = &sas[step..];
    }
    false
}

/// Interfaces worth a series: real links that carried traffic, and tunnels that have an
/// IPv4 address (Tailscale's utun). The system's link-local-only utuns are skipped.
fn keep_iface(i: &IfStat) -> bool {
    const SKIP: &[&str] = &["lo", "gif", "stf", "awdl", "llw", "anpi", "ap", "bridge", "XHC", "pktap", "iptap"];
    if !i.up || (i.ibytes == 0 && i.obytes == 0) || SKIP.iter().any(|p| i.name.starts_with(p)) {
        return false;
    }
    !i.name.starts_with("utun") || i.has_ipv4
}

// ---------------------------------------------------------------- filesystems

struct Fs {
    mount: String,
    size: u64,
    used: u64,
    avail: u64,
}

fn filesystems() -> Vec<Fs> {
    let mut p: *mut libc::statfs = std::ptr::null_mut();
    let n = unsafe { libc::getmntinfo(&mut p, libc::MNT_NOWAIT) };
    if n <= 0 || p.is_null() {
        return vec![];
    }
    let all = unsafe { std::slice::from_raw_parts(p, n as usize) };
    let mut out = Vec::new();
    let mut seen_containers: Vec<u64> = Vec::new();
    for s in all {
        if s.f_flags & libc::MNT_LOCAL as u32 == 0 {
            continue;
        }
        let fstype = unsafe { CStr::from_ptr(s.f_fstypename.as_ptr()) }.to_string_lossy();
        if !matches!(fstype.as_ref(), "apfs" | "hfs" | "exfat" | "msdos" | "ntfs") {
            continue;
        }
        let mount = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) }.to_string_lossy().into_owned();
        // System volumes other than the Data volume share its APFS container; skip them.
        let interesting = mount == "/" || mount == "/System/Volumes/Data" || mount.starts_with("/Volumes/");
        if !interesting {
            continue;
        }
        let bs = s.f_bsize as u64;
        let size = s.f_blocks * bs;
        let avail = s.f_bavail * bs;
        // APFS volumes in one container share its size (and free space): keep the first,
        // which is "/" for the boot container.
        if fstype == "apfs" {
            if seen_containers.contains(&s.f_blocks) {
                continue;
            }
            seen_containers.push(s.f_blocks);
        }
        out.push(Fs { mount, size, used: (s.f_blocks - s.f_bfree) * bs, avail });
    }
    out
}

// ---------------------------------------------------------------- collector

pub struct MacCollector {
    page: u64,
    memsize: Option<u64>,
    boot: u64,
    prev_ticks: Option<Vec<[u64; CPU_STATE_MAX]>>,
    logical: Option<u64>,
    physical: Option<u64>,
    perf: Option<u64>,
    eff: Option<u64>,
    me: SelfStats,
    gpu_seen: bool,
    disks_seen: bool,
}

impl MacCollector {
    pub fn new() -> Self {
        let boot = sysctl_struct::<libc::timeval>("kern.boottime").map(|t| t.tv_sec as u64).unwrap_or(0);
        MacCollector {
            page: unsafe { vm_page_size } as u64,
            memsize: sysctl_u64("hw.memsize"),
            boot,
            prev_ticks: None,
            logical: sysctl_u64("hw.logicalcpu"),
            physical: sysctl_u64("hw.physicalcpu"),
            perf: sysctl_u64("hw.perflevel0.logicalcpu"),
            eff: sysctl_u64("hw.perflevel1.logicalcpu"),
            me: SelfStats::default(),
            gpu_seen: false,
            disks_seen: false,
        }
    }
}

fn opt(v: Option<u64>) -> f64 {
    v.map(|x| x as f64).unwrap_or(f64::NAN)
}

impl Collector for MacCollector {
    fn boot_time(&self) -> u64 {
        self.boot
    }

    fn collect(&mut self, b: &mut FrameBuilder<'_>) {
        let t0 = std::time::Instant::now();
        let mut lap = Lap(t0);

        // CPU: tick deltas per core and overall.
        let ticks = per_core_ticks();
        let n_cores = ticks.as_ref().map(|t| t.len()).or(self.logical.map(|x| x as usize)).unwrap_or(0);
        let mut util = vec![f64::NAN; n_cores];
        let mut tot = (0u64, 0u64);
        if let (Some(cur), Some(prev)) = (&ticks, &self.prev_ticks) {
            if cur.len() == prev.len() {
                for (i, (c, p)) in cur.iter().zip(prev).enumerate() {
                    let d: Vec<u64> = (0..CPU_STATE_MAX).map(|k| c[k].wrapping_sub(p[k])).collect();
                    let all: u64 = d.iter().sum();
                    let busy = d[0] + d[1] + d[3];
                    if all > 0 {
                        util[i] = busy as f64 / all as f64;
                        tot.0 += busy;
                        tot.1 += all;
                    }
                }
            }
        }
        self.prev_ticks = ticks;
        b.gauge("node.cpu.utilization", &[], "ratio", if tot.1 > 0 { tot.0 as f64 / tot.1 as f64 } else { f64::NAN });
        for (i, u) in util.iter().enumerate() {
            b.gauge("node.cpu.core.utilization", &[("core", &i.to_string())], "ratio", *u);
        }
        b.push("node.cpu.logical", &[], "1", Kind::Info, opt(self.logical));
        b.push("node.cpu.physical", &[], "1", Kind::Info, opt(self.physical));
        if self.perf.is_some() {
            b.push("node.cpu.performance", &[], "1", Kind::Info, opt(self.perf));
            b.push("node.cpu.efficiency", &[], "1", Kind::Info, opt(self.eff));
        }

        let mut la = [f64::NAN; 3];
        if unsafe { libc::getloadavg(la.as_mut_ptr(), 3) } != 3 {
            la = [f64::NAN; 3];
        }
        b.gauge("node.load.1m", &[], "1", la[0]);
        b.gauge("node.load.5m", &[], "1", la[1]);
        b.gauge("node.load.15m", &[], "1", la[2]);

        lap.mark("cpu+load");
        // Memory.
        let vm = vm_stats();
        let pg = |f: fn(&libc::vm_statistics64) -> u64| vm.as_ref().map(|v| f(v) * self.page).map(|x| x as f64).unwrap_or(f64::NAN);
        let app = pg(|v| (v.internal_page_count as u64).saturating_sub(v.purgeable_count as u64));
        let wired = pg(|v| v.wire_count as u64);
        let compressed = pg(|v| v.compressor_page_count as u64);
        b.push("node.memory.total_bytes", &[], "bytes", Kind::Info, opt(self.memsize));
        b.gauge("node.memory.used_bytes", &[], "bytes", app + wired + compressed);
        b.gauge("node.memory.app_bytes", &[], "bytes", app);
        b.gauge("node.memory.wired_bytes", &[], "bytes", wired);
        b.gauge("node.memory.compressed_bytes", &[], "bytes", compressed);
        b.gauge("node.memory.cached_files_bytes", &[], "bytes", pg(|v| v.external_page_count as u64));
        // kern.memorystatus_vm_pressure_level: 1 normal, 2 warning, 4 critical → state 0/1/2.
        let pressure = sysctl_u64("kern.memorystatus_vm_pressure_level").map(|l| match l {
            1 => 0.0,
            2 => 1.0,
            4 => 2.0,
            _ => f64::NAN,
        });
        b.push("node.memory.pressure", &[], "state", Kind::State, pressure.unwrap_or(f64::NAN));
        let sw = sysctl_struct::<libc::xsw_usage>("vm.swapusage");
        b.gauge("node.swap.total_bytes", &[], "bytes", sw.map(|s| s.xsu_total as f64).unwrap_or(f64::NAN));
        b.gauge("node.swap.used_bytes", &[], "bytes", sw.map(|s| s.xsu_used as f64).unwrap_or(f64::NAN));
        b.counter("node.swap.in_bytes_rate", &[], "bytes/s", vm.as_ref().map(|v| v.swapins * self.page));
        b.counter("node.swap.out_bytes_rate", &[], "bytes/s", vm.as_ref().map(|v| v.swapouts * self.page));

        lap.mark("memory");
        // Filesystems.
        for fs in filesystems() {
            let l = [("mount", fs.mount.as_str())];
            b.gauge("node.fs.size_bytes", &l, "bytes", fs.size as f64);
            b.gauge("node.fs.used_bytes", &l, "bytes", fs.used as f64);
            b.gauge("node.fs.avail_bytes", &l, "bytes", fs.avail as f64);
        }

        lap.mark("filesystems");
        // Disk I/O (IOBlockStorageDriver Statistics).
        let mut disks: Vec<(String, [Option<u64>; 4])> = Vec::new();
        self.disks_seen |= for_each_service("IOBlockStorageDriver", "Statistics", |e, d| {
            // A driver without a media child (empty card reader) has nothing to report.
            let Some(name) = child_bsd_name(e) else { return };
            let g = |k| dict_number(d, k).map(|x| x as u64);
            disks.push((name, [g("Bytes (Read)"), g("Bytes (Write)"), g("Operations (Read)"), g("Operations (Write)")]));
        });
        disks.sort_by(|a, b| a.0.cmp(&b.0));
        for (dev, s) in &disks {
            let l = [("device", dev.as_str())];
            b.counter("node.disk.read_bytes_rate", &l, "bytes/s", s[0]);
            b.counter("node.disk.write_bytes_rate", &l, "bytes/s", s[1]);
            b.counter("node.disk.ops_rate", &l, "ops/s", s[2].zip(s[3]).map(|(r, w)| r + w));
        }

        lap.mark("disks (IOKit)");
        // Network.
        if let Some(ifs) = interfaces() {
            let mut ifs: Vec<_> = ifs.into_iter().filter(keep_iface).collect();
            ifs.sort_by(|a, b| a.name.cmp(&b.name));
            ifs.dedup_by(|a, b| a.name == b.name);
            for i in &ifs {
                let l = [("iface", i.name.as_str())];
                b.counter("node.net.rx_bytes_rate", &l, "bytes/s", Some(i.ibytes));
                b.counter("node.net.tx_bytes_rate", &l, "bytes/s", Some(i.obytes));
                b.counter("node.net.errors_rate", &l, "1/s", Some(i.errors));
                b.gauge("node.net.up", &l, "bool", if i.up { 1.0 } else { 0.0 });
            }
        }

        lap.mark("network");
        // GPU (IOAccelerator PerformanceStatistics); Apple silicon has one.
        let mut gpu: Option<(f64, f64)> = None;
        self.gpu_seen |= for_each_service("IOAccelerator", "PerformanceStatistics", |_, d| {
            if gpu.is_none() {
                let u = dict_number(d, "Device Utilization %").map(|p| p / 100.0).unwrap_or(f64::NAN);
                let m = dict_number(d, "In use system memory").unwrap_or(f64::NAN);
                gpu = Some((u, m));
            }
        });
        if let Some((u, m)) = gpu {
            b.gauge("node.gpu.utilization", &[], "ratio", u);
            b.gauge("node.gpu.memory_in_use_bytes", &[("kind", "unified")], "bytes", m);
        }

        lap.mark("gpu (IOKit)");
        // Uptime and process count.
        let now_s = (b.frame.ts_ms / 1000) as u64;
        b.gauge("node.uptime_seconds", &[], "s", if self.boot > 0 { now_s.saturating_sub(self.boot) as f64 } else { f64::NAN });
        b.push("node.boot_time", &[], "s", Kind::Info, if self.boot > 0 { self.boot as f64 } else { f64::NAN });
        let nproc = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        b.gauge("node.process.count", &[], "1", if nproc > 0 { nproc as f64 } else { f64::NAN });

        lap.mark("uptime+processes");
        self.me.push(b);
        self.me.tick_done(t0);
    }

    fn capabilities(&self) -> Vec<Capability> {
        let mut c = vec![
            available("node.cpu.utilization"),
            available("node.memory.pressure"),
            unavailable("node.memory.available_bytes", "macOS has no MemAvailable equivalent; use node.memory.pressure"),
            unavailable("node.memory.psi", "Linux-only (PSI)"),
            unavailable("node.cpu.frequency_hz", "needs private IOReport; optional feature, not built"),
            unavailable("node.temperature.celsius", "needs private IOHIDEventSystemClient; optional feature, not built"),
            unavailable("node.gpu.power_watts", "needs private IOReport; optional feature, not built"),
            unavailable("node.disk.health", "not collected yet (SMART Verified/Failing only, Phase 1)"),
            unavailable("node.oom_kill", "no node-level OOM counter on macOS; per-service jetsam exit reasons instead"),
            unavailable("node.tailscale.online", "collected by the tailscale source (Phase 1)"),
        ];
        if !self.gpu_seen {
            c.push(unavailable("node.gpu.utilization", "no IOAccelerator with PerformanceStatistics"));
        }
        if !self.disks_seen {
            c.push(unavailable("node.disk.read_bytes_rate", "no IOBlockStorageDriver statistics"));
        }
        c
    }
}
