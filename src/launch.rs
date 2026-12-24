//! `service-manager launch <id>`: the parent process of one launchd-managed service.
//!
//! launchd starts `[~/srv/bin/service-manager, launch, <id>]`. This process reads the
//! service's `launch.json` and secret files from the state directory, builds a clean
//! environment, `posix_spawn`s the real program as a child in the same process group,
//! and then stays as the parent: it forwards signals and exits with the child's status.
//!
//! Staying the parent is the point. macOS TCC attributes file access to the
//! "responsible process"; for a launchd job that is the job's own executable. If this
//! process `execve`d the service, the identity (and the Full Disk Access granted to
//! service-manager) would be lost. As a parent, the child inherits the grant.
//!
//! launchd remains the supervisor: this process never restarts anything. When it is
//! killed, launchd cleans up the process group (`AbandonProcessGroup` = false) and
//! relaunches the whole job according to `KeepAlive`.
//!
//! No async runtime is started here; the process is a few hundred KB of footprint.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util::{self, ERROR, INFO, WARN};
use crate::{log, paths};

/// Exit status when the configuration is unusable (sysexits EX_CONFIG).
const EX_CONFIG: i32 = 78;
/// Exit status when spawning failed (sysexits EX_OSERR).
const EX_OSERR: i32 = 71;

/// Default PATH when the declaration has none (same base as AMS).
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// `services/<id>/launch.json`, written by the controller (version 1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LaunchSpec {
    pub version: u32,
    /// argv[0] is a path, or a bare name looked up in `env.PATH` (or the default PATH).
    pub argv: Vec<String>,
    /// Working directory; relative program paths resolve against it.
    #[serde(default)]
    pub workdir: Option<String>,
    /// The complete environment of the child. Nothing is inherited from launchd.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Secret names; each is read from `secrets/<id>/<NAME>` and exported as `NAME`.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Same value as the plist's `ExitTimeOut` (launchd's default is 20 s). After a stop
    /// signal, `launch` SIGKILLs whatever is left of the process group 1 s before launchd
    /// would SIGKILL `launch` itself: launchd only kills the main pid, so a child that
    /// ignores SIGTERM would otherwise survive as an orphan (Phase 0 experiment 1).
    #[serde(default)]
    pub stop_timeout_s: Option<u32>,
    /// Scheduled job: record how the run ended in `last_run.json` (the controller polls, so a run
    /// shorter than its poll interval is only visible there).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub job: bool,
}

/// `services/<id>/last_run.json`: result of a scheduled job's latest finished run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastRun {
    pub launch_pid: i32,
    pub started_ms: i64,
    pub ended_ms: i64,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// Why the program never ran (missing secret, bad path, ...).
    #[serde(default)]
    pub error: Option<String>,
}

/// Default stop timeout, matching launchd's default `ExitTimeOut`.
pub const DEFAULT_STOP_TIMEOUT_S: u32 = 20;

/// `services/<id>/run.json`: who ran last, so the next start can find leftovers.
#[derive(Debug, Serialize, Deserialize)]
struct RunRecord {
    version: u32,
    launch_pid: i32,
    launch_start: u64,
    child_pid: i32,
    child_start: u64,
}

/// What `--print` shows. Names only: no env or secret values.
#[derive(Debug, Serialize)]
pub struct Resolved {
    pub id: String,
    pub spec: String,
    pub program: String,
    pub argv: Vec<String>,
    pub workdir: Option<String>,
    pub env_names: Vec<String>,
    pub secret_names: Vec<String>,
    pub missing_secrets: Vec<String>,
}

#[derive(Debug)]
pub struct Error {
    pub code: i32,
    pub msg: String,
}

fn config_err(msg: impl Into<String>) -> Error {
    Error { code: EX_CONFIG, msg: msg.into() }
}

pub fn main(id: &str, print: bool) -> i32 {
    let mut job = None;
    match run(id, print, &mut job) {
        Ok(code) => code,
        Err(e) => {
            if let Some(started) = job {
                write_last_run(id, started, Some(e.code), None, Some(e.msg.clone()));
            }
            log!(ERROR, "launch", "{id}: {}", e.msg);
            e.code
        }
    }
}

/// `job` is set to the start time once this turns out to be a run of a scheduled job.
fn run(id: &str, print: bool, job: &mut Option<i64>) -> Result<i32, Error> {
    let started = util::now_ms();
    if !util::valid_id(id) {
        return Err(config_err(format!("invalid service id {id:?}")));
    }
    let state = paths::state_dir();
    check_dir(&state)?;
    check_dir(&state.join("services"))?;
    check_dir(&paths::service_dir(id))?;
    let spec_path = paths::launch_spec(id);
    let raw = read_private(&spec_path, false)?;
    let spec: LaunchSpec = serde_json::from_slice(&raw)
        .map_err(|e| config_err(format!("{}: {e}", spec_path.display())))?;
    if spec.job && !print {
        *job = Some(started);
    }
    validate(&spec)?;

    let program = resolve_program(&spec)?;
    let (secrets, missing) = load_secrets(id, &spec.secrets)?;

    if print {
        let r = Resolved {
            id: id.to_string(),
            spec: spec_path.display().to_string(),
            program: program.display().to_string(),
            argv: spec.argv.clone(),
            workdir: spec.workdir.clone(),
            env_names: spec.env.keys().cloned().collect(),
            secret_names: spec.secrets.clone(),
            missing_secrets: missing.clone(),
        };
        println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        return Ok(if missing.is_empty() { 0 } else { EX_CONFIG });
    }
    if !missing.is_empty() {
        return Err(config_err(format!("missing secrets: {}", missing.join(", "))));
    }

    // Be the leader of our own process group (launchd already makes jobs session
    // leaders). Group cleanup below must never reach whoever started us from a shell.
    unsafe {
        if libc::getpgrp() != libc::getpid() && libc::setpgid(0, 0) != 0 {
            return Err(Error { code: EX_OSERR, msg: format!("setpgid: {}", std::io::Error::last_os_error()) });
        }
    }
    reap_stale(id)?;

    if let Some(dir) = &spec.workdir {
        std::env::set_current_dir(dir)
            .map_err(|e| config_err(format!("workdir {dir}: {e}")))?;
    }

    let mut envp: Vec<CString> = Vec::with_capacity(spec.env.len() + secrets.len());
    for (k, v) in &spec.env {
        envp.push(cstring(format!("{k}={v}").into_bytes())?);
    }
    for (k, v) in secrets {
        let mut kv = k.into_bytes();
        kv.push(b'=');
        kv.extend_from_slice(&v);
        envp.push(cstring(kv)?);
    }
    let argv: Vec<CString> = spec
        .argv
        .iter()
        .map(|a| cstring(a.as_bytes().to_vec()))
        .collect::<Result<_, _>>()?;
    let path = cstring(program.as_os_str().as_bytes().to_vec())?;

    let stop_timeout = spec.stop_timeout_s.unwrap_or(DEFAULT_STOP_TIMEOUT_S);
    spawn_and_wait(id, &path, &argv, &envp, stop_timeout, *job)
}

/// If the previous run of this service left processes behind (its `launch` was SIGKILLed
/// by launchd or by hand, and the child ignored the SIGTERM launchd sent to the group),
/// kill that whole process group before starting a new one, so two instances never
/// fight over the same port or files. Identity is checked by pid + start time.
fn reap_stale(id: &str) -> Result<(), Error> {
    use crate::procutil::{ident, pgrp_members};
    let path = paths::service_dir(id).join("run.json");
    let Ok(raw) = read_private(&path, false) else { return Ok(()) };
    let Ok(rec) = serde_json::from_slice::<RunRecord>(&raw) else { return Ok(()) };
    let me = unsafe { libc::getpid() };
    if rec.launch_pid == me {
        return Ok(());
    }
    if ident(rec.launch_pid).is_some_and(|p| p.start == rec.launch_start) {
        return Err(Error {
            code: 75, // EX_TEMPFAIL: launchd retries after ThrottleInterval
            msg: format!("another launch for this service is running (pid {})", rec.launch_pid),
        });
    }
    // Members of the old group that started no earlier than the old child are its leftovers.
    let old = rec.launch_pid;
    let stale: Vec<i32> = pgrp_members(old)
        .into_iter()
        .filter(|p| ident(*p).is_some_and(|i| i.pgid == old && i.start >= rec.child_start))
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    log!(WARN, "launch", "{id}: previous run left pids {stale:?} in process group {old}; sending SIGKILL");
    for p in &stale {
        unsafe { libc::kill(*p, libc::SIGKILL) };
    }
    for _ in 0..40 {
        if stale.iter().all(|p| ident(*p).is_none_or(|i| i.pgid != old)) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(Error { code: 75, msg: format!("leftover pids {stale:?} did not exit after SIGKILL") })
}

fn write_run_record(id: &str, child: libc::pid_t) {
    use crate::procutil::ident;
    let me = unsafe { libc::getpid() };
    let (Some(l), Some(c)) = (ident(me), ident(child)) else { return };
    let rec = RunRecord { version: 1, launch_pid: me, launch_start: l.start, child_pid: child, child_start: c.start };
    write_state(id, "run.json", &serde_json::to_vec(&rec).unwrap_or_default());
}

fn write_last_run(id: &str, started_ms: i64, code: Option<i32>, signal: Option<i32>, error: Option<String>) {
    let rec = LastRun { launch_pid: unsafe { libc::getpid() }, started_ms, ended_ms: util::now_ms(), code, signal, error };
    write_state(id, "last_run.json", &serde_json::to_vec(&rec).unwrap_or_default());
}

/// Atomically replaces `services/<id>/<name>` (0600). Best effort: the service runs either way.
fn write_state(id: &str, name: &str, body: &[u8]) {
    let dir = paths::service_dir(id);
    let tmp = dir.join(format!(".{name}.{}", unsafe { libc::getpid() }));
    let res = (|| -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(body)?;
        std::fs::rename(&tmp, dir.join(name))
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        log!(WARN, "launch", "{id}: could not write {name}: {e}");
    }
}

/// SIGKILL every other member of our process group (the child and its descendants).
fn kill_group_except_self(id: &str) {
    let me = unsafe { libc::getpid() };
    let pgid = unsafe { libc::getpgrp() };
    if pgid != me {
        log!(ERROR, "launch", "{id}: not a process group leader; refusing group kill");
        return;
    }
    let others: Vec<i32> = crate::procutil::pgrp_members(pgid).into_iter().filter(|p| *p != me).collect();
    log!(WARN, "launch", "{id}: stop timeout reached; sending SIGKILL to {others:?}");
    for p in others {
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
}

fn cstring(b: Vec<u8>) -> Result<CString, Error> {
    CString::new(b).map_err(|_| config_err("value contains a NUL byte"))
}

pub fn validate(spec: &LaunchSpec) -> Result<(), Error> {
    if spec.version != 1 {
        return Err(config_err(format!("unsupported launch.json version {}", spec.version)));
    }
    if spec.argv.is_empty() || spec.argv[0].is_empty() {
        return Err(config_err("argv is empty"));
    }
    for k in spec.env.keys() {
        if k.is_empty() || k.contains('=') || k.contains('\0') {
            return Err(config_err(format!("invalid env name {k:?}")));
        }
    }
    for name in &spec.secrets {
        if !valid_secret_name(name) {
            return Err(config_err(format!("invalid secret name {name:?}")));
        }
        if spec.env.contains_key(name) {
            return Err(config_err(format!("secret {name} also appears in env")));
        }
    }
    if let Some(w) = &spec.workdir {
        if !w.starts_with('/') {
            return Err(config_err(format!("workdir must be absolute: {w}")));
        }
    }
    Ok(())
}

/// Secret names: `^[A-Z_][A-Z0-9_]*$`, at most 64 bytes.
pub fn valid_secret_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// argv[0] with a `/` is used as is (relative to workdir); a bare name is searched in PATH.
fn resolve_program(spec: &LaunchSpec) -> Result<PathBuf, Error> {
    let a0 = &spec.argv[0];
    if a0.contains('/') {
        let p = PathBuf::from(a0);
        let full = match (&spec.workdir, p.is_absolute()) {
            (Some(w), false) => Path::new(w).join(p),
            _ => p,
        };
        if !is_executable(&full) {
            return Err(config_err(format!("program not executable: {}", full.display())));
        }
        return Ok(full);
    }
    let search = spec.env.get("PATH").map(String::as_str).unwrap_or(DEFAULT_PATH);
    for dir in search.split(':').filter(|d| !d.is_empty()) {
        let cand = Path::new(dir).join(a0);
        if is_executable(&cand) {
            return Ok(cand);
        }
    }
    Err(config_err(format!("{a0} not found in PATH {search}")))
}

fn is_executable(p: &Path) -> bool {
    let Ok(c) = CString::new(p.as_os_str().as_bytes()) else { return false };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe {
        libc::stat(c.as_ptr(), &mut st) == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && libc::access(c.as_ptr(), libc::X_OK) == 0
    }
}

type Secrets = Vec<(String, Vec<u8>)>;

fn load_secrets(id: &str, names: &[String]) -> Result<(Secrets, Vec<String>), Error> {
    let mut out = Vec::new();
    let mut missing = Vec::new();
    if names.is_empty() {
        return Ok((out, missing));
    }
    let dir = paths::secret_dir(id);
    check_dir(&paths::state_dir().join("secrets"))?;
    check_dir(&dir)?;
    for name in names {
        let p = dir.join(name);
        match read_private(&p, true) {
            Ok(v) if v.is_empty() => missing.push(name.clone()),
            Ok(v) => out.push((name.clone(), v)),
            Err(e) if e.code == -2 => missing.push(name.clone()),
            Err(e) => return Err(e),
        }
    }
    Ok((out, missing))
}

/// Directories on the launch path must be owned by us and not group/other writable:
/// whoever can write them can run code with service-manager's TCC grants.
fn check_dir(p: &Path) -> Result<(), Error> {
    let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| config_err("NUL in path"))?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(config_err(format!("{}: {e}", p.display())));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat(&fd).map_err(|e| config_err(format!("{}: {e}", p.display())))?;
    check_owner_mode(p, &st, 0o022)
}

fn check_owner_mode(p: &Path, st: &libc::stat, forbidden: u32) -> Result<(), Error> {
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(config_err(format!("{} is owned by uid {}, expected {euid}", p.display(), st.st_uid)));
    }
    let mode = st.st_mode as u32 & 0o7777;
    if mode & forbidden != 0 {
        return Err(config_err(format!("{} has mode {mode:o}; tighten it (chmod go-rwx)", p.display())));
    }
    Ok(())
}

fn fstat(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// Opens without following symlinks, checks owner and mode on the open fd, then reads it.
/// Secrets must be 0600-ish (no group/other bits at all); launch.json must not be
/// group/other writable. A missing file returns `Error { code: -2 }`.
fn read_private(p: &Path, secret: bool) -> Result<Vec<u8>, Error> {
    let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| config_err("NUL in path"))?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Err(Error { code: -2, msg: format!("{} not found", p.display()) });
        }
        return Err(config_err(format!("{}: {e}", p.display())));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat(&fd).map_err(|e| config_err(format!("{}: {e}", p.display())))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(config_err(format!("{} is not a regular file", p.display())));
    }
    check_owner_mode(p, &st, if secret { 0o077 } else { 0o022 })?;
    let mut buf = Vec::new();
    std::fs::File::from(fd)
        .read_to_end(&mut buf)
        .map_err(|e| config_err(format!("{}: {e}", p.display())))?;
    if secret && buf.contains(&0) {
        return Err(config_err(format!("secret {} contains a NUL byte", p.display())));
    }
    Ok(buf)
}

/// Signals forwarded to the child. SIGKILL/SIGSTOP cannot be caught; launchd's
/// process-group cleanup covers SIGKILL of this process.
const FORWARD: &[libc::c_int] = &[
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGWINCH,
];

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

fn spawn_and_wait(id: &str, path: &CString, argv: &[CString], envp: &[CString], stop_timeout_s: u32, job: Option<i64>) -> Result<i32, Error> {
    let os_err = |what: &str, rc: libc::c_int| Error {
        code: EX_OSERR,
        msg: format!("{what}: {}", std::io::Error::from_raw_os_error(rc)),
    };
    let mut argv_p: Vec<*mut libc::c_char> = argv.iter().map(|a| a.as_ptr() as *mut _).collect();
    argv_p.push(std::ptr::null_mut());
    let mut envp_p: Vec<*mut libc::c_char> = envp.iter().map(|a| a.as_ptr() as *mut _).collect();
    envp_p.push(std::ptr::null_mut());

    unsafe {
        // Block the forwarded signals and SIGCHLD before spawning, so nothing is lost
        // between spawn and sigwait. The child gets an empty mask and default handlers.
        let mut waitset: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut waitset);
        for s in FORWARD {
            libc::sigaddset(&mut waitset, *s);
        }
        libc::sigaddset(&mut waitset, libc::SIGCHLD);
        libc::sigaddset(&mut waitset, libc::SIGALRM);
        // Under SIG_DFL, macOS discards SIGCHLD at generation time even while it is
        // blocked, so sigwait would never see it. A no-op handler keeps it pending.
        // The handler never runs: every signal in the set stays blocked.
        extern "C" fn noop(_: libc::c_int) {}
        for s in FORWARD.iter().chain(&[libc::SIGCHLD, libc::SIGALRM]) {
            libc::signal(*s, noop as *const () as libc::sighandler_t);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &waitset, std::ptr::null_mut());

        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        let rc = libc::posix_spawnattr_init(&mut attr);
        if rc != 0 {
            return Err(os_err("posix_spawnattr_init", rc));
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::posix_spawnattr_setsigmask(&mut attr, &empty);
        let mut deflt: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut deflt);
        for s in FORWARD.iter().chain(&[libc::SIGCHLD, libc::SIGPIPE, libc::SIGALRM]) {
            libc::sigaddset(&mut deflt, *s);
        }
        libc::posix_spawnattr_setsigdefault(&mut attr, &deflt);
        #[allow(unused_mut)]
        let mut flags = libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETSIGDEF;
        #[cfg(target_os = "macos")]
        {
            // Only fds 0-2 reach the child.
            flags |= libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
        }
        libc::posix_spawnattr_setflags(&mut attr, flags as libc::c_short);

        let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut fa);
        #[cfg(target_os = "macos")]
        for fd in 0..3 {
            posix_spawn_file_actions_addinherit_np(&mut fa, fd);
        }

        let mut pid: libc::pid_t = 0;
        let rc = libc::posix_spawn(&mut pid, path.as_ptr(), &fa, &attr, argv_p.as_ptr(), envp_p.as_ptr());
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut attr);
        if rc != 0 {
            return Err(os_err(&format!("spawn {}", path.to_string_lossy()), rc));
        }
        log!(INFO, "launch", "{id}: started pid {pid} ({}), parent pid {}", path.to_string_lossy(), libc::getpid());
        write_run_record(id, pid);

        let mut stopping = false;
        loop {
            let mut sig: libc::c_int = 0;
            if libc::sigwait(&waitset, &mut sig) != 0 {
                continue;
            }
            if sig == libc::SIGCHLD {
                let mut status: libc::c_int = 0;
                let r = libc::waitpid(pid, &mut status, libc::WNOHANG);
                if r == pid {
                    return Ok(finish(id, pid, status, job));
                }
                continue;
            }
            if sig == libc::SIGALRM {
                kill_group_except_self(id);
                continue;
            }
            if !stopping && (sig == libc::SIGTERM || sig == libc::SIGINT) {
                stopping = true;
                let after = stop_timeout_s.saturating_sub(1).max(1);
                libc::alarm(after);
                log!(INFO, "launch", "{id}: stop requested; SIGKILL to the group in {after} s if still running");
            }
            log!(INFO, "launch", "{id}: forwarding signal {sig} to pid {pid}");
            if libc::kill(pid, sig) != 0 {
                // ESRCH: the child exited and its SIGCHLD is still queued; reap it now.
                let mut status: libc::c_int = 0;
                if libc::waitpid(pid, &mut status, libc::WNOHANG) == pid {
                    return Ok(finish(id, pid, status, job));
                }
            }
        }
    }
}

/// Exit the way the child did, so launchd records the same exit code or signal.
fn finish(id: &str, pid: libc::pid_t, status: libc::c_int, job: Option<i64>) -> i32 {
    if let Some(started) = job {
        let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
        let signal = libc::WIFSIGNALED(status).then(|| libc::WTERMSIG(status));
        write_last_run(id, started, code, signal, None);
    }
    if libc::WIFEXITED(status) {
        let code = libc::WEXITSTATUS(status);
        log!(INFO, "launch", "{id}: pid {pid} exited with status {code}");
        return code;
    }
    if libc::WIFSIGNALED(status) {
        let sig = libc::WTERMSIG(status);
        log!(INFO, "launch", "{id}: pid {pid} killed by signal {sig}");
        unsafe {
            // Re-raise with default disposition and no core file of our own.
            let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
            libc::signal(sig, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(sig);
        }
        return 128 + sig;
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(argv: &[&str]) -> LaunchSpec {
        LaunchSpec {
            version: 1,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            workdir: None,
            env: BTreeMap::new(),
            secrets: vec![],
            stop_timeout_s: None,
            job: false,
        }
    }

    #[test]
    fn validation() {
        assert!(validate(&spec(&["/bin/echo", "hi"])).is_ok());
        assert!(validate(&spec(&[])).is_err());
        let mut s = spec(&["/bin/echo"]);
        s.version = 2;
        assert!(validate(&s).is_err());
        let mut s = spec(&["/bin/echo"]);
        s.workdir = Some("relative".into());
        assert!(validate(&s).is_err());
        let mut s = spec(&["/bin/echo"]);
        s.secrets = vec!["TOKEN".into()];
        s.env.insert("TOKEN".into(), "x".into());
        assert!(validate(&s).is_err());
        let mut s = spec(&["/bin/echo"]);
        s.secrets = vec!["bad-name".into()];
        assert!(validate(&s).is_err());
    }

    #[test]
    fn unknown_fields_rejected() {
        let r: Result<LaunchSpec, _> = serde_json::from_str(r#"{"version":1,"argv":["/bin/true"],"nope":1}"#);
        assert!(r.is_err());
    }

    #[test]
    fn program_resolution() {
        let s = spec(&["sh"]);
        // /bin/sh, or /usr/bin/sh first on usrmerged Linux.
        let p = resolve_program(&s).unwrap();
        assert!(p.ends_with("bin/sh") && p.is_absolute(), "{p:?}");
        let mut s = spec(&["sh"]);
        s.env.insert("PATH".into(), "/nonexistent".into());
        assert!(resolve_program(&s).is_err());
        assert!(resolve_program(&spec(&["/nonexistent/x"])).is_err());
    }
}
