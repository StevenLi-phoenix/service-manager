//! `service-manager dev ...`: developer commands used by the Phase 0 experiments.
//! They print JSON on stdout and are safe to run on production hosts (read-only unless
//! a path argument says otherwise).

use lexopt::prelude::*;

const USAGE: &str = "\
service-manager dev <command>

    wait-exit <pid>...          Block until each pid exits (kqueue NOTE_EXIT on macOS, pidfd on Linux);
                                prints one JSON line per exit with the wall-clock time
    footprint <pid>...          Print memory footprint (macOS phys_footprint / Linux RSS) per pid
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
