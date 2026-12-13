//! macOS collectors (no root, no private frameworks).

/// `phys_footprint` of a process (Activity Monitor's "Memory"), via `proc_pid_rusage`.
pub fn pid_footprint(pid: i32) -> Option<u64> {
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut ri as *mut _ as *mut libc::rusage_info_t)
    };
    (rc == 0).then_some(ri.ri_phys_footprint)
}
