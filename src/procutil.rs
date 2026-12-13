//! Process identity and process-group membership, without spawning `ps`.

/// A process as seen now: its group and a start time that, together with the pid,
/// identifies it across pid reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcIdent {
    pub pid: i32,
    pub pgid: i32,
    /// macOS: start time in microseconds since the epoch; Linux: clock ticks since boot.
    pub start: u64,
}

#[cfg(target_os = "macos")]
pub fn ident(pid: i32) -> Option<ProcIdent> {
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut bi as *mut _ as *mut libc::c_void, size) };
    (n == size).then(|| ProcIdent {
        pid,
        pgid: bi.pbi_pgid as i32,
        start: bi.pbi_start_tvsec * 1_000_000 + bi.pbi_start_tvusec,
    })
}

#[cfg(target_os = "linux")]
pub fn ident(pid: i32) -> Option<ProcIdent> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm may contain spaces and parentheses: fields start after the last ')'.
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // rest[0] = state (field 3); pgrp = field 5 → f[2]; starttime = field 22 → f[19]
    Some(ProcIdent { pid, pgid: f.get(2)?.parse().ok()?, start: f.get(19)?.parse().ok()? })
}

/// Pids currently in process group `pgid` (any uid we can see).
#[cfg(target_os = "macos")]
pub fn pgrp_members(pgid: i32) -> Vec<i32> {
    const PROC_PGRP_ONLY: u32 = 2;
    let mut buf = vec![0i32; 256];
    loop {
        let bytes = (buf.len() * 4) as i32;
        let n = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid as u32, buf.as_mut_ptr() as *mut libc::c_void, bytes) };
        if n <= 0 {
            return vec![];
        }
        if n < bytes {
            buf.truncate(n as usize / 4);
            buf.retain(|p| *p > 0);
            return buf;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

#[cfg(target_os = "linux")]
pub fn pgrp_members(pgid: i32) -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|p| ident(*p).is_some_and(|i| i.pgid == pgid))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_identity_and_group() {
        let me = std::process::id() as i32;
        let id = ident(me).expect("own ident");
        assert_eq!(id.pid, me);
        assert_eq!(id.pgid, unsafe { libc::getpgrp() });
        assert!(id.start > 0);
        assert_eq!(ident(me), Some(id), "start time is stable");
        assert!(pgrp_members(id.pgid).contains(&me));
    }
}
