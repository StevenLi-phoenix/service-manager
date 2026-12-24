//! launchd primitives (macOS, architecture §5.2): plist generation, `launchctl` calls on the
//! `gui/<uid>` domain, lenient parsers for `launchctl print` / `list`, and a kqueue exit
//! watcher. Semantics were measured in Phase 0 (docs/evidence/phase0-launchd.md).
//!
//! Every call takes a label that must start with this controller's prefix: labels outside the
//! prefix belong to someone else and are never touched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::log;
use crate::model::spec::{Restart, Schedule};
use crate::util::{INFO, WARN};

// ---------------------------------------------------------------- plist

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Inputs of a service plist.
#[derive(Debug, Clone)]
pub struct ServicePlist<'a> {
    pub label: &'a str,
    pub bin: &'a Path,
    pub id: &'a str,
    pub restart: Restart,
    pub throttle_s: u32,
    pub stop_timeout_s: u32,
    pub process_type: &'a str,
    pub stdout: &'a Path,
    pub stderr: &'a Path,
    /// Set when the state directory is not the default one `launch` would use.
    pub state_dir: Option<&'a Path>,
    /// Scheduled job: launchd starts it at these times only, and never relaunches it.
    pub schedule: Option<&'a Schedule>,
}

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n";

fn kv_str(o: &mut String, k: &str, v: &str) {
    o.push_str(&format!("\t<key>{k}</key>\n\t<string>{}</string>\n", esc(v)));
}
fn kv_int(o: &mut String, k: &str, v: u32) {
    o.push_str(&format!("\t<key>{k}</key>\n\t<integer>{v}</integer>\n"));
}
fn kv_bool(o: &mut String, k: &str, v: bool) {
    o.push_str(&format!("\t<key>{k}</key>\n\t<{v}/>\n"));
}
fn args(o: &mut String, a: &[&str]) {
    o.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for x in a {
        o.push_str(&format!("\t\t<string>{}</string>\n", esc(x)));
    }
    o.push_str("\t</array>\n");
}
fn env(o: &mut String, state_dir: Option<&Path>) {
    if let Some(d) = state_dir {
        o.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
        o.push_str(&format!("\t\t<key>SERVICE_MANAGER_STATE_DIR</key>\n\t\t<string>{}</string>\n", esc(&d.display().to_string())));
        o.push_str("\t</dict>\n");
    }
}

fn schedule_keys(o: &mut String, s: &Schedule) {
    if let Some(n) = s.every_s {
        kv_int(o, "StartInterval", n);
    }
    if s.calendar.is_empty() {
        return;
    }
    o.push_str("\t<key>StartCalendarInterval</key>\n\t<array>\n");
    for e in &s.calendar {
        o.push_str("\t\t<dict>\n");
        for (k, v) in [("Minute", Some(e.minute)), ("Hour", e.hour), ("Day", e.day), ("Weekday", e.weekday), ("Month", e.month)] {
            if let Some(v) = v {
                o.push_str(&format!("\t\t\t<key>{k}</key>\n\t\t\t<integer>{v}</integer>\n"));
            }
        }
        o.push_str("\t\t</dict>\n");
    }
    o.push_str("\t</array>\n");
}

/// KeepAlive per restart policy (Phase 0 verified all three).
fn keepalive(o: &mut String, r: Restart) {
    match r {
        Restart::Always => kv_bool(o, "KeepAlive", true),
        Restart::Never => kv_bool(o, "KeepAlive", false),
        Restart::OnFailure => o.push_str(
            "\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t\t<key>Crashed</key>\n\t\t<true/>\n\t</dict>\n",
        ),
    }
}

pub fn service_plist(p: &ServicePlist<'_>) -> String {
    let mut o = String::from(HEAD);
    kv_str(&mut o, "Label", p.label);
    args(&mut o, &[&p.bin.display().to_string(), "launch", p.id]);
    env(&mut o, p.state_dir);
    kv_bool(&mut o, "RunAtLoad", p.schedule.is_none());
    match p.schedule {
        None => keepalive(&mut o, p.restart),
        Some(s) => {
            keepalive(&mut o, Restart::Never);
            schedule_keys(&mut o, s);
        }
    }
    kv_int(&mut o, "ThrottleInterval", p.throttle_s);
    kv_int(&mut o, "ExitTimeOut", p.stop_timeout_s);
    kv_str(&mut o, "ProcessType", p.process_type);
    kv_str(&mut o, "LimitLoadToSessionType", "Aqua");
    kv_str(&mut o, "StandardOutPath", &p.stdout.display().to_string());
    kv_str(&mut o, "StandardErrorPath", &p.stderr.display().to_string());
    o.push_str("</dict>\n</plist>\n");
    o
}

/// The controller's own LaunchAgent: `[bin, controller]`, always kept alive.
pub fn controller_plist(label: &str, bin: &Path, log: &Path, state_dir: Option<&Path>) -> String {
    let mut o = String::from(HEAD);
    kv_str(&mut o, "Label", label);
    args(&mut o, &[&bin.display().to_string(), "controller"]);
    env(&mut o, state_dir);
    kv_bool(&mut o, "RunAtLoad", true);
    kv_bool(&mut o, "KeepAlive", true);
    kv_int(&mut o, "ThrottleInterval", 10);
    kv_int(&mut o, "ExitTimeOut", 10);
    kv_str(&mut o, "ProcessType", "Standard");
    kv_str(&mut o, "LimitLoadToSessionType", "Aqua");
    kv_str(&mut o, "StandardOutPath", &log.display().to_string());
    kv_str(&mut o, "StandardErrorPath", &log.display().to_string());
    o.push_str("</dict>\n</plist>\n");
    o
}

// ---------------------------------------------------------------- launchctl

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrintInfo {
    pub state: Option<String>,
    pub pid: Option<i32>,
    pub runs: Option<i64>,
    pub last_exit_code: Option<i64>,
    pub last_signal: Option<String>,
}

/// Parses the top level of `launchctl print gui/<uid>/<label>`. The format is not an API:
/// unknown or missing fields stay None.
pub fn parse_print(text: &str) -> PrintInfo {
    let mut p = PrintInfo::default();
    for line in text.lines() {
        // Top-level fields are indented with exactly one tab.
        let Some(rest) = line.strip_prefix('\t') else { continue };
        if rest.starts_with('\t') {
            continue;
        }
        let Some((k, v)) = rest.split_once(" = ") else { continue };
        let v = v.trim();
        match k.trim() {
            "state" => p.state = Some(v.to_string()),
            "pid" => p.pid = v.parse().ok(),
            "runs" => p.runs = v.parse().ok(),
            "last exit code" => p.last_exit_code = v.parse().ok(),
            "last terminating signal" => p.last_signal = Some(v.to_string()),
            _ => {}
        }
    }
    p
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListEntry {
    pub pid: Option<i32>,
    /// Last exit status; negative = terminated by that signal.
    pub status: Option<i64>,
}

/// `launchctl list`: `PID\tStatus\tLabel` lines.
pub fn parse_list(text: &str) -> HashMap<String, ListEntry> {
    let mut m = HashMap::new();
    for line in text.lines().skip(1) {
        let mut it = line.split('\t');
        let (Some(pid), Some(st), Some(label)) = (it.next(), it.next(), it.next()) else { continue };
        m.insert(label.trim().to_string(), ListEntry { pid: pid.trim().parse().ok(), status: st.trim().parse().ok() });
    }
    m
}

#[derive(Debug, Clone)]
pub struct Launchctl {
    bin: PathBuf,
    uid: u32,
    prefix: String,
}

#[derive(Debug)]
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Launchctl {
    pub fn new(bin: PathBuf, prefix: &str) -> Launchctl {
        Launchctl { bin, uid: unsafe { libc::getuid() }, prefix: format!("{prefix}.") }
    }

    pub fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self, label: &str) -> Result<String, String> {
        if !label.starts_with(&self.prefix) || label.len() == self.prefix.len() {
            return Err(format!("refusing to touch {label:?}: not under {}", self.prefix));
        }
        Ok(format!("{}/{label}", self.domain()))
    }

    /// Runs launchctl with a 30 s limit; logs every call with its duration.
    pub async fn run(&self, args: &[&str]) -> Result<Out, String> {
        let t0 = Instant::now();
        let fut = tokio::process::Command::new(&self.bin).args(args).kill_on_drop(true).output();
        let out = tokio::time::timeout(std::time::Duration::from_secs(30), fut)
            .await
            .map_err(|_| format!("launchctl {}: timed out", args.join(" ")))?
            .map_err(|e| format!("launchctl {}: {e}", args.join(" ")))?;
        let o = Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        };
        // `print` and `list` are observations; log them at debug to keep the log readable.
        let lvl = if matches!(args.first(), Some(&"print") | Some(&"list")) { crate::util::DEBUG } else { INFO };
        log!(lvl, "launchctl", "{} -> {} in {} ms{}", args.join(" "), o.code, t0.elapsed().as_millis(), if o.stderr.is_empty() { String::new() } else { format!(": {}", o.stderr) });
        Ok(o)
    }

    async fn simple(&self, args: &[&str]) -> Result<(), String> {
        let o = self.run(args).await?;
        if o.code != 0 {
            return Err(format!("launchctl {} failed ({}): {}", args.join(" "), o.code, if o.stderr.is_empty() { o.stdout.trim() } else { &o.stderr }));
        }
        Ok(())
    }

    pub async fn enable(&self, label: &str) -> Result<(), String> {
        self.simple(&["enable", &self.target(label)?]).await
    }
    pub async fn disable(&self, label: &str) -> Result<(), String> {
        self.simple(&["disable", &self.target(label)?]).await
    }
    pub async fn bootstrap(&self, label: &str, plist: &Path) -> Result<(), String> {
        self.target(label)?;
        self.simple(&["bootstrap", &self.domain(), &plist.display().to_string()]).await
    }
    /// Returns immediately; the job stops in the background (watch the pid for the exit).
    pub async fn bootout(&self, label: &str) -> Result<(), String> {
        let o = self.run(&["bootout", &self.target(label)?]).await?;
        // 3 = "No such process" (not loaded): already the desired outcome.
        if o.code != 0 && o.code != 3 && !o.stderr.contains("No such process") {
            return Err(format!("launchctl bootout {label} failed ({}): {}", o.code, o.stderr));
        }
        Ok(())
    }
    pub async fn kill(&self, signal: &str, label: &str) -> Result<(), String> {
        self.simple(&["kill", signal, &self.target(label)?]).await
    }
    pub async fn kickstart(&self, label: &str) -> Result<(), String> {
        self.simple(&["kickstart", &self.target(label)?]).await
    }
    /// None when the job is not loaded.
    pub async fn print(&self, label: &str) -> Result<Option<PrintInfo>, String> {
        let o = self.run(&["print", &self.target(label)?]).await?;
        if o.code != 0 {
            return Ok(None);
        }
        Ok(Some(parse_print(&o.stdout)))
    }
    /// Our jobs only (labels under the prefix).
    pub async fn list(&self) -> Result<HashMap<String, ListEntry>, String> {
        let o = self.run(&["list"]).await?;
        if o.code != 0 {
            return Err(format!("launchctl list failed ({}): {}", o.code, o.stderr));
        }
        let mut m = parse_list(&o.stdout);
        m.retain(|k, _| k.starts_with(&self.prefix));
        Ok(m)
    }
    /// Whether the `gui/<uid>` domain exists (a GUI login session is present).
    pub async fn gui_session(&self) -> bool {
        let d = self.domain();
        self.run(&["print", &d]).await.is_ok_and(|o| o.code == 0)
    }
}

// ---------------------------------------------------------------- exit watcher

/// How a watched process ended.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExitStatus {
    pub pid: i32,
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

pub fn decode_status(pid: i32, status: i32) -> ExitStatus {
    if libc::WIFEXITED(status) {
        ExitStatus { pid, code: Some(libc::WEXITSTATUS(status)), signal: None }
    } else if libc::WIFSIGNALED(status) {
        ExitStatus { pid, code: None, signal: Some(libc::WTERMSIG(status)) }
    } else {
        ExitStatus { pid, code: None, signal: None }
    }
}

/// kqueue `EVFILT_PROC NOTE_EXIT|NOTE_EXITSTATUS` on a dedicated thread. Works for non-child
/// processes of the same uid and carries the wait status (Phase 0).
pub struct ExitWatcher {
    kq: i32,
}

impl ExitWatcher {
    pub fn start(tx: tokio::sync::mpsc::UnboundedSender<ExitStatus>) -> std::io::Result<ExitWatcher> {
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(std::io::Error::last_os_error());
        }
        std::thread::Builder::new().name("kqueue-exit".into()).spawn(move || {
            let ts = libc::timespec { tv_sec: 1, tv_nsec: 0 };
            loop {
                let mut evs: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
                let n = unsafe { libc::kevent(kq, std::ptr::null(), 0, evs.as_mut_ptr(), evs.len() as i32, &ts) };
                if tx.is_closed() {
                    return;
                }
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        log!(WARN, "kqueue", "kevent: {e}");
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    continue;
                }
                for ev in &evs[..n as usize] {
                    if ev.filter == libc::EVFILT_PROC && ev.fflags & libc::NOTE_EXIT != 0 {
                        let st = decode_status(ev.ident as i32, ev.data as i32);
                        if tx.send(st).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
        Ok(ExitWatcher { kq })
    }

    /// Registers `pid`; Err(ESRCH) if it is already gone.
    pub fn watch(&self, pid: i32) -> std::io::Result<()> {
        let ev = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let rc = unsafe { libc::kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(r: Restart) -> String {
        service_plist(&ServicePlist {
            label: "app.lishuyu.service-manager.asr",
            bin: Path::new("/Users/u/srv/bin/service-manager"),
            id: "asr",
            restart: r,
            throttle_s: 10,
            stop_timeout_s: 330,
            process_type: "Standard",
            stdout: Path::new("/Users/u/srv/logs/asr/stdout.log"),
            stderr: Path::new("/Users/u/srv/logs/asr/stderr.log"),
            state_dir: None,
            schedule: None,
        })
    }

    const BODY_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>app.lishuyu.service-manager.asr</string>
	<key>ProgramArguments</key>
	<array>
		<string>/Users/u/srv/bin/service-manager</string>
		<string>launch</string>
		<string>asr</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
"#;
    const BODY_TAIL: &str = r#"	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>ExitTimeOut</key>
	<integer>330</integer>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>StandardOutPath</key>
	<string>/Users/u/srv/logs/asr/stdout.log</string>
	<key>StandardErrorPath</key>
	<string>/Users/u/srv/logs/asr/stderr.log</string>
</dict>
</plist>
"#;

    #[test]
    fn plist_snapshots_per_restart_policy() {
        let always = format!("{BODY_HEAD}\t<key>KeepAlive</key>\n\t<true/>\n{BODY_TAIL}");
        let never = format!("{BODY_HEAD}\t<key>KeepAlive</key>\n\t<false/>\n{BODY_TAIL}");
        let onfail = format!(
            "{BODY_HEAD}\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t\t<key>Crashed</key>\n\t\t<true/>\n\t</dict>\n{BODY_TAIL}"
        );
        assert_eq!(params(Restart::Always), always);
        assert_eq!(params(Restart::Never), never);
        assert_eq!(params(Restart::OnFailure), onfail);
        // plutil accepts all three, and the state dir override shows up as an env var.
        let d = std::env::temp_dir().join(format!("sm-plist-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for (i, body) in [always, never, onfail].iter().enumerate() {
            let f = d.join(format!("{i}.plist"));
            std::fs::write(&f, body).unwrap();
            let st = std::process::Command::new("/usr/bin/plutil").arg("-lint").arg("-s").arg(&f).status().unwrap();
            assert!(st.success(), "plutil rejected policy {i}");
        }
        let with_env = service_plist(&ServicePlist { state_dir: Some(Path::new("/tmp/a&b")), ..ServicePlistDefaults::get() });
        assert!(with_env.contains("<key>SERVICE_MANAGER_STATE_DIR</key>\n\t\t<string>/tmp/a&amp;b</string>"));
        let sched = Schedule {
            calendar: vec![crate::model::spec::CalendarEntry { minute: 10, hour: Some(4), day: None, weekday: Some(0), month: None }],
            ..Default::default()
        };
        let job = service_plist(&ServicePlist { schedule: Some(&sched), ..ServicePlistDefaults::get() });
        assert!(job.contains("<key>RunAtLoad</key>\n\t<false/>\n\t<key>KeepAlive</key>\n\t<false/>"), "{job}");
        assert!(job.contains("<key>Minute</key>\n\t\t\t<integer>10</integer>\n\t\t\t<key>Hour</key>\n\t\t\t<integer>4</integer>\n\t\t\t<key>Weekday</key>"), "{job}");
        let every = service_plist(&ServicePlist { schedule: Some(&Schedule { every_s: Some(3600), ..Default::default() }), ..ServicePlistDefaults::get() });
        assert!(every.contains("<key>StartInterval</key>\n\t<integer>3600</integer>"), "{every}");
        for (i, body) in [job, every].iter().enumerate() {
            let f = d.join(format!("job{i}.plist"));
            std::fs::write(&f, body).unwrap();
            assert!(std::process::Command::new("/usr/bin/plutil").arg("-lint").arg("-s").arg(&f).status().unwrap().success());
        }
        let controller = controller_plist("app.lishuyu.service-manager.controller", Path::new("/x/service-manager"), Path::new("/x/controller.log"), None);
        let f = d.join("controller.plist");
        std::fs::write(&f, &controller).unwrap();
        assert!(std::process::Command::new("/usr/bin/plutil").arg("-lint").arg("-s").arg(&f).status().unwrap().success());
        assert!(controller.contains("<string>controller</string>"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    struct ServicePlistDefaults;
    impl ServicePlistDefaults {
        fn get() -> ServicePlist<'static> {
            ServicePlist {
                label: "app.lishuyu.service-manager.x",
                bin: Path::new("/b"),
                id: "x",
                restart: Restart::Always,
                throttle_s: 10,
                stop_timeout_s: 20,
                process_type: "Standard",
                stdout: Path::new("/o"),
                stderr: Path::new("/e"),
                state_dir: None,
                schedule: None,
            }
        }
    }

    #[test]
    fn parsers() {
        let print = "gui/501/app.x = {\n\tactive count = 1\n\tstate = running\n\tpid = 4242\n\truns = 3\n\tlast exit code = 1\n\tlast terminating signal = Segmentation fault: 11\n\tenvironment = {\n\t\tpid = 9\n\t}\n}\n";
        let p = parse_print(print);
        assert_eq!(p, PrintInfo { state: Some("running".into()), pid: Some(4242), runs: Some(3), last_exit_code: Some(1), last_signal: Some("Segmentation fault: 11".into()) });
        let never = parse_print("x = {\n\tstate = not running\n\tlast exit code = (never exited)\n}\n");
        assert_eq!(never.last_exit_code, None);
        assert_eq!(never.pid, None);
        let list = "PID\tStatus\tLabel\n123\t0\tapp.lishuyu.service-manager.a\n-\t-9\tapp.lishuyu.service-manager.b\n-\t0\tcom.apple.x\n";
        let m = parse_list(list);
        assert_eq!(m["app.lishuyu.service-manager.a"], ListEntry { pid: Some(123), status: Some(0) });
        assert_eq!(m["app.lishuyu.service-manager.b"], ListEntry { pid: None, status: Some(-9) });
    }

    #[test]
    fn foreign_labels_are_refused() {
        let l = Launchctl::new(PathBuf::from("/usr/bin/false"), "app.lishuyu.service-manager");
        assert!(l.target("com.apple.Finder").is_err());
        assert!(l.target("app.lishuyu.service-manager.").is_err());
        assert!(l.target("app.lishuyu.service-managerx.a").is_err());
        assert_eq!(l.target("app.lishuyu.service-manager.asr").unwrap(), format!("gui/{}/app.lishuyu.service-manager.asr", unsafe { libc::getuid() }));
    }

    #[test]
    fn kqueue_reports_exit_status() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let w = ExitWatcher::start(tx).unwrap();
        let mut c = std::process::Command::new("/bin/sh").args(["-c", "sleep 0.3; exit 7"]).spawn().unwrap();
        w.watch(c.id() as i32).unwrap();
        let st = rx.blocking_recv().unwrap();
        assert_eq!(st, ExitStatus { pid: c.id() as i32, code: Some(7), signal: None });
        let _ = c.wait();
        assert!(w.watch(c.id() as i32).is_err(), "reaped pid is gone");
    }
}
