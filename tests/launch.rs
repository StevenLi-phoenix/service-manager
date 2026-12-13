//! End-to-end tests of `service-manager launch` against a temporary state directory.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_service-manager");

struct State {
    dir: PathBuf,
}

impl State {
    fn new(name: &str) -> State {
        let dir = std::env::temp_dir().join(format!("sm-launch-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        mkdir(&dir);
        mkdir(&dir.join("services"));
        mkdir(&dir.join("secrets"));
        State { dir }
    }

    fn service(&self, id: &str, spec: serde_json::Value) {
        let d = self.dir.join("services").join(id);
        mkdir(&d);
        let f = d.join("launch.json");
        std::fs::write(&f, serde_json::to_vec(&spec).unwrap()).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn secret(&self, id: &str, name: &str, value: &str) {
        let d = self.dir.join("secrets").join(id);
        if !d.exists() {
            mkdir(&d);
        }
        let f = d.join(name);
        std::fs::write(&f, value).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args).env("SERVICE_MANAGER_STATE_DIR", &self.dir);
        c
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn sh(script: &str) -> serde_json::Value {
    serde_json::json!({"version": 1, "argv": ["/bin/sh", "-c", script], "env": {"FOO": "bar", "PATH": "/usr/bin:/bin"}})
}

#[test]
fn clean_env_with_secret() {
    let s = State::new("env");
    let mut spec = sh("env | sort");
    spec["secrets"] = serde_json::json!(["API_TOKEN"]);
    s.service("envsvc", spec);
    s.secret("envsvc", "API_TOKEN", "s3cret");
    let out = s.cmd(&["launch", "envsvc"]).env("LEAKY", "1").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let env = String::from_utf8_lossy(&out.stdout);
    assert!(env.contains("FOO=bar"), "{env}");
    assert!(env.contains("API_TOKEN=s3cret"), "{env}");
    assert!(!env.contains("LEAKY"), "inherited env leaked: {env}");
    assert!(!env.contains("SERVICE_MANAGER_STATE_DIR"), "inherited env leaked: {env}");
}

#[test]
fn print_shows_names_not_values() {
    let s = State::new("print");
    let mut spec = sh("true");
    spec["secrets"] = serde_json::json!(["API_TOKEN", "OTHER"]);
    s.service("p", spec);
    s.secret("p", "API_TOKEN", "s3cret");
    let out = s.cmd(&["launch", "p", "--print"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("s3cret") && !text.contains("bar"), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["program"], "/bin/sh");
    assert_eq!(v["missing_secrets"], serde_json::json!(["OTHER"]));
    assert_eq!(out.status.code(), Some(78));
}

#[test]
fn exit_code_propagates() {
    let s = State::new("exit");
    s.service("e", sh("exit 7"));
    let st = s.cmd(&["launch", "e"]).status().unwrap();
    assert_eq!(st.code(), Some(7));
}

#[test]
fn child_signal_is_reraised() {
    let s = State::new("sig");
    s.service("k", sh("kill -9 $$"));
    let st = s.cmd(&["launch", "k"]).status().unwrap();
    assert_eq!(st.signal(), Some(9), "{st:?}");
}

#[test]
fn sigterm_is_forwarded() {
    let s = State::new("fwd");
    // The child traps TERM and exits 42 so we can tell forwarding happened.
    s.service("t", sh("trap 'exit 42' TERM; echo ready; while :; do sleep 0.05; done"));
    let mut child = s.cmd(&["launch", "t"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut buf = [0u8; 6];
    std::io::Read::read_exact(&mut out, &mut buf).unwrap();
    assert_eq!(&buf, b"ready\n");
    unsafe { libc_kill(child.id() as i32, 15) };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert_eq!(st.code(), Some(42), "{st:?}");
            break;
        }
        assert!(Instant::now() < deadline, "launch did not exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn loose_permissions_are_refused() {
    let s = State::new("perm");
    s.service("w", sh("true"));
    let d = s.dir.join("services").join("w");
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
    let out = s.cmd(&["launch", "w"]).output().unwrap();
    assert_eq!(out.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&out.stderr).contains("mode 777"));
}

#[test]
fn group_readable_secret_is_refused() {
    let s = State::new("secperm");
    let mut spec = sh("true");
    spec["secrets"] = serde_json::json!(["API_TOKEN"]);
    s.service("g", spec);
    s.secret("g", "API_TOKEN", "x");
    let f = s.dir.join("secrets/g/API_TOKEN");
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    let st = s.cmd(&["launch", "g"]).status().unwrap();
    assert_eq!(st.code(), Some(78));
}

#[test]
fn missing_secret_fails() {
    let s = State::new("nosec");
    let mut spec = sh("true");
    spec["secrets"] = serde_json::json!(["API_TOKEN"]);
    s.service("m", spec);
    mkdir(&s.dir.join("secrets/m"));
    let st = s.cmd(&["launch", "m"]).status().unwrap();
    assert_eq!(st.code(), Some(78));
}

#[test]
fn invalid_id_and_missing_spec() {
    let s = State::new("ids");
    assert_eq!(s.cmd(&["launch", "Bad_Id"]).status().unwrap().code(), Some(78));
    assert_eq!(s.cmd(&["launch", "absent"]).status().unwrap().code(), Some(78));
}

#[test]
fn workdir_is_applied() {
    let s = State::new("wd");
    let mut spec = sh("pwd -P");
    spec["workdir"] = serde_json::json!("/");
    s.service("w", spec);
    let out = s.cmd(&["launch", "w"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "/");
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn wait_exit(child: &mut std::process::Child, secs: u64) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return st;
        }
        assert!(Instant::now() < deadline, "process did not exit in {secs} s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc_kill(pid, 0) == 0 }
}

/// A child that ignores SIGTERM is SIGKILLed by launch at stop_timeout_s - 1.
#[test]
fn stop_timeout_kills_term_ignoring_child() {
    let s = State::new("stoptimeout");
    let mut spec = sh("trap '' TERM; echo ready; while :; do sleep 0.05; done");
    spec["stop_timeout_s"] = serde_json::json!(2);
    s.service("st", spec);
    let mut child = s.cmd(&["launch", "st"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut buf = [0u8; 6];
    std::io::Read::read_exact(&mut out, &mut buf).unwrap();
    let t0 = Instant::now();
    unsafe { libc_kill(child.id() as i32, 15) };
    let st = wait_exit(&mut child, 6);
    let took = t0.elapsed();
    assert_eq!(st.signal(), Some(9), "{st:?}");
    assert!(took >= Duration::from_millis(900) && took < Duration::from_secs(3), "{took:?}");
}

/// After launch is SIGKILLed, the next start kills the orphaned child of the previous run.
#[test]
fn next_start_reaps_orphans_of_previous_run() {
    let s = State::new("reap");
    s.service("r", sh("trap '' TERM; echo $$; while :; do sleep 0.05; done"));
    let mut first = s.cmd(&["launch", "r"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(first.stdout.take().unwrap()), &mut line).unwrap();
    let orphan: i32 = line.trim().parse().unwrap();
    // Wait until run.json exists, then SIGKILL the first launch.
    let rec = s.dir.join("services/r/run.json");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rec.exists() {
        assert!(Instant::now() < deadline, "run.json not written");
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc_kill(first.id() as i32, 9) };
    first.wait().unwrap();
    assert!(alive(orphan), "orphan should survive its parent's SIGKILL");
    // A new start for a short-lived command: it must reap the orphan first.
    s.service("r", sh("exit 0"));
    let out = s.cmd(&["launch", "r"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("previous run left pids"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!alive(orphan), "orphan {orphan} still alive");
}
