//! `launchctl` calls and plist rendering for the cutover tool (architecture §5.2).
//! `launchctl` is looked up in PATH, so tests inject a fake.

use std::path::Path;
use std::process::Command;

use crate::model::spec::{Desired, Restart, ServiceSpec};

pub fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

pub fn service_label(prefix: &str, id: &str) -> String {
    format!("{prefix}.service-manager.{id}")
}

/// Runs `launchctl <args>`; Err carries the exit code and output.
pub fn launchctl(args: &[&str]) -> Result<String, (i32, String)> {
    crate::log!(crate::util::DEBUG, "cutover", "launchctl {}", args.join(" "));
    match Command::new("launchctl").args(args).output() {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => Err((
            o.status.code().unwrap_or(-1),
            format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)).trim().to_string(),
        )),
        Err(e) => Err((-1, format!("launchctl: {e}"))),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    NotLoaded,
    Loaded { pid: Option<i64>, state: String },
}

impl Job {
    pub fn pid(&self) -> Option<i64> {
        match self {
            Job::Loaded { pid, .. } => *pid,
            Job::NotLoaded => None,
        }
    }
}

/// `launchctl print gui/<uid>/<label>`, parsed loosely (the text is not an API).
pub fn print(label: &str) -> Job {
    match launchctl(&["print", &format!("{}/{label}", domain())]) {
        Ok(text) => {
            let pid = text.lines().find_map(|l| l.trim().strip_prefix("pid = ")).and_then(|p| p.trim().parse().ok());
            let state = text.lines().find_map(|l| l.trim().strip_prefix("state = ")).unwrap_or("unknown").trim().to_string();
            Job::Loaded { pid, state }
        }
        Err(_) => Job::NotLoaded,
    }
}

pub fn bootstrap(plist: &Path) -> Result<(), String> {
    launchctl(&["bootstrap", &domain(), &plist.display().to_string()]).map(|_| ()).map_err(|(c, m)| format!("launchctl bootstrap {} failed ({c}): {m}", plist.display()))
}

/// Bootout by label; a job that is not loaded is not an error.
pub fn bootout(label: &str) -> Result<(), String> {
    match launchctl(&["bootout", &format!("{}/{label}", domain())]) {
        Ok(_) => Ok(()),
        Err(_) if print(label) == Job::NotLoaded => Ok(()),
        Err((c, m)) => Err(format!("launchctl bootout {label} failed ({c}): {m}")),
    }
}

pub fn enable(label: &str) -> Result<(), String> {
    launchctl(&["enable", &format!("{}/{label}", domain())]).map(|_| ()).map_err(|(c, m)| format!("launchctl enable {label} failed ({c}): {m}"))
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn kv_str(out: &mut String, k: &str, v: &str) {
    out.push_str(&format!("\t<key>{}</key>\n\t<string>{}</string>\n", esc(k), esc(v)));
}

fn kv_int(out: &mut String, k: &str, v: u32) {
    out.push_str(&format!("\t<key>{}</key>\n\t<integer>{v}</integer>\n", esc(k)));
}

fn kv_bool(out: &mut String, k: &str, v: bool) {
    out.push_str(&format!("\t<key>{}</key>\n\t<{}/>\n", esc(k), if v { "true" } else { "false" }));
}

fn args(out: &mut String, argv: &[String]) {
    out.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for a in argv {
        out.push_str(&format!("\t\t<string>{}</string>\n", esc(a)));
    }
    out.push_str("\t</array>\n");
}

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n";
const TAIL: &str = "</dict>\n</plist>\n";

/// The LaunchAgent of one service (architecture §5.2 table). argv/env/secrets stay out of the
/// plist: `service-manager launch <id>` reads them from `launch.json`.
pub fn service_plist(label: &str, sm_bin: &Path, spec: &ServiceSpec, logs_dir: &Path) -> String {
    let mut o = String::from(HEAD);
    kv_str(&mut o, "Label", label);
    args(&mut o, &[sm_bin.display().to_string(), "launch".into(), spec.id.clone()]);
    match spec.launchd.restart {
        Restart::Always => kv_bool(&mut o, "KeepAlive", true),
        Restart::Never => kv_bool(&mut o, "KeepAlive", false),
        Restart::OnFailure => o.push_str("\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t\t<key>Crashed</key>\n\t\t<true/>\n\t</dict>\n"),
    }
    kv_int(&mut o, "ThrottleInterval", spec.launchd.throttle_s);
    kv_int(&mut o, "ExitTimeOut", spec.launchd.stop_timeout_s);
    kv_str(&mut o, "ProcessType", &spec.launchd.process_type);
    kv_str(&mut o, "StandardOutPath", &logs_dir.join("stdout.log").display().to_string());
    kv_str(&mut o, "StandardErrorPath", &logs_dir.join("stderr.log").display().to_string());
    kv_bool(&mut o, "RunAtLoad", spec.desired == Desired::Running);
    kv_str(&mut o, "LimitLoadToSessionType", "Aqua");
    if let Ok(sd) = std::env::var("SERVICE_MANAGER_STATE_DIR") {
        o.push_str(&format!("\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>SERVICE_MANAGER_STATE_DIR</key>\n\t\t<string>{}</string>\n\t</dict>\n", esc(&sd)));
    }
    o.push_str(TAIL);
    o
}

/// A one-shot job that runs `argv` once and writes its stdout to `out`.
pub fn oneshot_plist(label: &str, argv: &[String], out: &Path, err: &Path) -> String {
    let mut o = String::from(HEAD);
    kv_str(&mut o, "Label", label);
    args(&mut o, argv);
    kv_bool(&mut o, "RunAtLoad", true);
    kv_bool(&mut o, "KeepAlive", false);
    kv_str(&mut o, "StandardOutPath", &out.display().to_string());
    kv_str(&mut o, "StandardErrorPath", &err.display().to_string());
    if let Ok(sd) = std::env::var("SERVICE_MANAGER_STATE_DIR") {
        o.push_str(&format!("\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>SERVICE_MANAGER_STATE_DIR</key>\n\t\t<string>{}</string>\n\t</dict>\n", esc(&sd)));
    }
    o.push_str(TAIL);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::spec::*;

    #[test]
    fn plist_shape() {
        let spec = ServiceSpec {
            id: "asr".into(),
            node: "mini".into(),
            description: String::new(),
            runtime: RuntimeKind::Launchd,
            desired: Desired::Running,
            exec: Exec { argv: vec!["x".into()], workdir: None, env: Default::default(), secrets: vec![] },
            launchd: LaunchdOpts { restart: Restart::OnFailure, throttle_s: 5, stop_timeout_s: 330, process_type: "Standard".into() },
            health: vec![],
            logs: LogOpts::default(),
            stop: StopOpts::default(),
            tcc: vec![],
            docker: Default::default(),
            schedule: None,
            depends_on: vec![],
            labels: Default::default(),
        };
        let p = service_plist("app.lishuyu.service-manager.asr", Path::new("/Users/u/srv/bin/service-manager"), &spec, Path::new("/Users/u/srv/logs/asr"));
        assert!(p.contains("<string>app.lishuyu.service-manager.asr</string>"));
        assert!(p.contains("<string>launch</string>\n\t\t<string>asr</string>"));
        assert!(p.contains("<key>SuccessfulExit</key>\n\t\t<false/>"));
        assert!(p.contains("<key>ExitTimeOut</key>\n\t<integer>330</integer>"));
        assert!(p.contains("/Users/u/srv/logs/asr/stderr.log"));
        assert_eq!(esc("a<b&\"c\""), "a&lt;b&amp;&quot;c&quot;");
    }
}
