//! `import-ams` and `cutover-from-ams` against a fake AMS tree in a temporary HOME, with fake
//! `launchctl` (PATH) and `ams` executables. A watcher thread plays the service: when the fake
//! launchd has a job for it, it serves the health URL on the imported port.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_service-manager");
const SECRET_VALUE: &str = "s3cr3t-value-never-printed";

const FAKE_LAUNCHCTL: &str = r#"#!/bin/sh
set -eu
d="$FAKE_LAUNCHD"
echo "$*" >> "$d/calls.log"
cmd="$1"; shift
val_of() { sed -n "/<key>$1<\/key>/{n;s/.*<string>\(.*\)<\/string>.*/\1/p;}" "$2"; }
case "$cmd" in
print)
  l="${1##*/}"
  if [ -e "$d/job.$l" ]; then printf '%s = {\n\tstate = running\n\tpid = %s\n}\n' "$1" "$(cat "$d/job.$l")"; exit 0; fi
  echo "Could not find service \"$l\" in domain for user gui: 501" >&2; exit 113 ;;
bootstrap)
  p="$2"; l=$(val_of Label "$p")
  if [ -e "$d/fail-bootstrap-$l" ]; then echo "Bootstrap failed: 5: Input/output error" >&2; exit 5; fi
  if [ -e "$d/job.$l" ]; then echo "Bootstrap failed: 37: Operation already in progress" >&2; exit 37; fi
  case "$l" in *.fdaprobe) printf '{"fda": true, "detail": "fake"}\n' > "$(val_of StandardOutPath "$p")" ;; esac
  n=$(( $(cat "$d/counter" 2>/dev/null || echo 1000) + 1 )); echo "$n" > "$d/counter"
  echo "$n" > "$d/job.$l" ;;
bootout)
  rm -f "$d/job.${1##*/}" ;;
enable|disable|kill|kickstart) : ;;
*) echo "fake launchctl: unsupported $cmd" >&2; exit 64 ;;
esac
"#;

const FAKE_AMS: &str = r#"#!/bin/sh
set -eu
d="$AMS_STATE_DIR/fake"
[ "$1" = ctl ] || exit 2
op="$2"; id="${3:-}"
echo "$op $id" >> "$d/calls.log"
case "$op" in
status)
  printf '{"ok": true, "services": {'
  first=1
  for f in "$d"/svc.*; do
    [ -e "$f" ] || continue
    sid="${f##*/svc.}"; st=$(cat "$f")
    [ "$first" = 1 ] || printf ','
    first=0
    if [ "$st" = running ]; then pid=4242; else pid=null; fi
    printf '"%s": {"id": "%s", "status": "%s", "pid": %s}' "$sid" "$sid" "$st" "$pid"
  done
  printf '}}\n' ;;
stop|start)
  if [ ! -e "$d/svc.$id" ]; then echo '{"ok": false, "error": "unknown service"}'; exit 1; fi
  if [ "$op" = stop ]; then echo stopped > "$d/svc.$id"; else echo running > "$d/svc.$id"; fi
  echo '{"ok": true}' ;;
*) echo '{"ok": false, "error": "bad op"}'; exit 1 ;;
esac
"#;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Fixture {
    home: PathBuf,
    port_asr: u16,
    port_bili: u16,
    stop: Arc<AtomicBool>,
}

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn chmod(p: &Path, mode: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let home = std::env::temp_dir().join(format!("sm-cut-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let ams = home.join("srv/.ams");
        let (port_asr, port_bili) = (free_port(), free_port());
        write(
            &ams.join("services/asr/service.toml"),
            r#"id = "asr"
name = "FunASR + mlx-whisper"
secrets = ["ASR_TOKEN"]
[start]
argv = ["python", "asr_service.py", "--port", "${PORT_main}"]
workdir = "asr-service"
[env]
MODEL_DIR = "/opt/models"
SELF_URL = "http://127.0.0.1:${PORT_main}/v1"
[ports]
main = 0
[health]
kind = "http"
port = "main"
path = "/health"
interval_s = 30
start_period_s = 1
[restart]
policy = "always"
max_retries = 20
backoff_s = 5
backoff_max_s = 300
[stop]
timeout_s = 20
[logging]
format = "level-prefix"
"#,
        );
        write(
            &ams.join("services/bili-svc/service.toml"),
            &format!(
                r#"id = "bili-svc"
secrets = []
[start]
argv = [".venv/bin/python", "-m", "bili_svc", "--config", "/Volumes/MiniSSD/bili/config.toml"]
workdir = "app"
[runtime]
kind = "uv"
sync = true
[ports]
main = {port_bili}
[health]
kind = "http"
port = "main"
path = "healthz"
interval_s = 10.5
timeout_s = 2
start_period_s = 0
[stop]
signal = "SIGTERM"
timeout_s = 330
[restart]
policy = "always"
backoff_s = 15
"#
            ),
        );
        write(
            &ams.join("services/kaorou-daemon/service.toml"),
            r#"id = "kaorou-daemon"
[start]
argv = ["/bin/sh", "kaorou-env.sh", "daemon"]
[stop]
timeout_s = 14400
[restart]
policy = "always"
backoff_s = 30
"#,
        );
        write(&ams.join("services/global-awareness/service.toml"), "id = \"global-awareness\"\n[start]\nargv = [\"/bin/sleep\", \"1000\"]\n");
        for retired in ["service-ops", "ams-watch", "intake"] {
            write(&ams.join(format!("services/{retired}/service.toml")), &format!("id = \"{retired}\"\n[start]\nargv = [\"/bin/true\"]\n"));
        }
        write(&ams.join("state/ports.json"), &json!({"version": 1, "ports": {"asr": {"main": port_asr}, "bili-svc": {"main": port_bili}}}).to_string());
        write(&ams.join("secrets/asr/ASR_TOKEN"), SECRET_VALUE);
        chmod(&ams.join("secrets/asr/ASR_TOKEN"), 0o600);
        for id in ["asr", "bili-svc", "kaorou-daemon"] {
            write(&ams.join(format!("services/{id}/root/data/marker")), id);
        }
        // Fake AMS harness state: everything running except global-awareness (not loaded).
        for id in ["asr", "bili-svc", "kaorou-daemon", "service-ops", "ams-watch", "intake"] {
            write(&ams.join(format!("fake/svc.{id}")), "running\n");
        }
        write(&ams.join("fake/calls.log"), "");
        let ams_bin = home.join("srv/ams/.venv/bin/ams");
        write(&ams_bin, FAKE_AMS);
        chmod(&ams_bin, 0o755);
        let fakebin = home.join("fakebin");
        write(&fakebin.join("launchctl"), FAKE_LAUNCHCTL);
        chmod(&fakebin.join("launchctl"), 0o755);
        let fl = home.join("fakelaunchd");
        std::fs::create_dir_all(&fl).unwrap();
        write(&fl.join("calls.log"), "");
        // AMS supervisor LaunchAgents are loaded, their plists present.
        write(&fl.join("job.app.lishuyu.ams"), "900\n");
        write(&fl.join("job.app.lishuyu.ams-watch"), "901\n");
        for l in ["app.lishuyu.ams", "app.lishuyu.ams-watch"] {
            write(&home.join(format!("Library/LaunchAgents/{l}.plist")), &format!("<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{l}</string>\n</dict>\n</plist>\n"));
        }
        // The installed binary.
        let sm = home.join("srv/bin/service-manager");
        std::fs::create_dir_all(sm.parent().unwrap()).unwrap();
        std::fs::copy(BIN, &sm).unwrap();
        let f = Fixture { home, port_asr, port_bili, stop: Arc::new(AtomicBool::new(false)) };
        f.serve_when_loaded("app.lishuyu.service-manager.asr", port_asr, "/health");
        f
    }

    fn state(&self) -> PathBuf {
        self.home.join("state")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        let path = format!("{}:{}", self.home.join("fakebin").display(), std::env::var("PATH").unwrap_or_default());
        c.args(args)
            .env("HOME", &self.home)
            .env("PATH", path)
            .env("SERVICE_MANAGER_STATE_DIR", self.state())
            .env("FAKE_LAUNCHD", self.home.join("fakelaunchd"))
            .env("SERVICE_MANAGER_CUTOVER_POLL_MS", "50")
            .env_remove("SERVICE_MANAGER_HUB")
            .env_remove("SERVICE_MANAGER_TOKEN")
            .env_remove("SERVICE_MANAGER_AMS_BIN");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn import(&self) -> Value {
        let o = self.run(&["import-ams", "--json"]);
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(o.status.success(), "import-ams failed: {}\n{}", &out[..out.len().min(3000)], String::from_utf8_lossy(&o.stderr));
        serde_json::from_str(&out).unwrap()
    }

    fn job(&self, label: &str) -> bool {
        self.home.join("fakelaunchd").join(format!("job.{label}")).exists()
    }

    fn ams_calls(&self) -> String {
        std::fs::read_to_string(self.home.join("srv/.ams/fake/calls.log")).unwrap()
    }

    fn ams_state(&self, id: &str) -> String {
        std::fs::read_to_string(self.home.join(format!("srv/.ams/fake/svc.{id}"))).unwrap().trim().to_string()
    }

    fn journal(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state().join("cutover.json")).unwrap()).unwrap()
    }

    fn phase(&self, id: &str) -> String {
        self.journal()["services"].as_array().unwrap().iter().find(|e| e["id"] == id).unwrap()["phase"].as_str().unwrap().to_string()
    }

    /// Plays the service: while the fake launchd has a job for `label`, answer HTTP 200 on `path`.
    fn serve_when_loaded(&self, label: &str, port: u16, path: &str) {
        let job = self.home.join("fakelaunchd").join(format!("job.{label}"));
        let stop = self.stop.clone();
        let path = path.to_string();
        std::thread::spawn(move || {
            let mut listener: Option<std::net::TcpListener> = None;
            while !stop.load(Ordering::Relaxed) {
                if job.exists() {
                    if listener.is_none() {
                        if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                            l.set_nonblocking(true).unwrap();
                            listener = Some(l);
                        }
                    }
                } else {
                    listener = None;
                }
                if let Some(l) = &listener {
                    if let Ok((mut s, _)) = l.accept() {
                        s.set_nonblocking(false).unwrap();
                        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut buf = [0u8; 2048];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let ok = req.starts_with(&format!("GET {path} "));
                        let status = if ok { "200 OK" } else { "404 Not Found" };
                        let _ = s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").as_bytes());
                        continue;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn read_toml(p: &Path) -> Value {
    let t: toml::Value = toml::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    serde_json::to_value(t).unwrap()
}

#[test]
fn import_ams_env_ports_health_parity() {
    let f = Fixture::new("import");
    let v = f.import();
    let h = f.home.display().to_string();
    assert_eq!(v["retired"], json!(["ams-watch", "intake", "service-ops"]));
    assert_eq!(v["errors"], 0);

    let asr = read_toml(&f.state().join("imported-ams/services/asr.toml"));
    let home = format!("{h}/srv/var/asr");
    let want_env: BTreeMap<String, String> = [
        ("PATH", "/usr/local/bin:/usr/bin:/bin".to_string()),
        ("HOME", home.clone()),
        ("LANG", "C.UTF-8".into()),
        ("PYTHONUNBUFFERED", "1".into()),
        ("AMS_SERVICE_ID", "asr".into()),
        ("AMS_DATA_DIR", format!("{home}/data")),
        ("PORT_main", f.port_asr.to_string()),
        ("MODEL_DIR", "/opt/models".into()),
        ("SELF_URL", format!("http://127.0.0.1:{}/v1", f.port_asr)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let got_env: BTreeMap<String, String> = serde_json::from_value(asr["exec"]["env"].clone()).unwrap();
    assert_eq!(got_env, want_env);
    assert_eq!(asr["exec"]["argv"], json!(["python", "asr_service.py", "--port", f.port_asr.to_string()]));
    assert_eq!(asr["exec"]["workdir"], format!("{home}/asr-service"));
    assert_eq!(asr["exec"]["secrets"], json!(["ASR_TOKEN"]));
    assert_eq!(asr["health"][0]["kind"], "http");
    assert_eq!(asr["health"][0]["target"], format!("http://127.0.0.1:{}/health", f.port_asr));
    assert_eq!(asr["health"][0]["interval_s"], 30);
    assert_eq!(asr["health"][0]["start_grace_s"], 1);
    assert_eq!(asr["launchd"]["restart"], "always");
    assert_eq!(asr["launchd"]["throttle_s"], 5);
    assert_eq!(asr["launchd"]["stop_timeout_s"], 20);
    assert_eq!(asr["logs"]["format"], "level-prefix");
    assert_eq!(asr["tcc"], json!(["fda"]));
    assert_eq!(asr["node"], "mini");
    assert_eq!(asr["runtime"], "launchd");
    assert_eq!(asr["desired"], "running");
    assert_eq!(asr["labels"]["ams.ports"], format!("main={}", f.port_asr));

    // uv project: venv under the workdir, PATH prepend, fixed port, float interval rounded up.
    let bili = read_toml(&f.state().join("imported-ams/services/bili-svc.toml"));
    let wd = format!("{h}/srv/var/bili-svc/app");
    assert_eq!(bili["exec"]["env"]["VIRTUAL_ENV"], format!("{wd}/.venv"));
    assert_eq!(bili["exec"]["env"]["PATH"], format!("{wd}/.venv/bin:/usr/local/bin:/usr/bin:/bin"));
    assert_eq!(bili["exec"]["env"]["PORT_main"], f.port_bili.to_string());
    assert_eq!(bili["health"][0]["target"], format!("http://127.0.0.1:{}/healthz", f.port_bili));
    assert_eq!(bili["health"][0]["interval_s"], 11);
    assert_eq!(bili["health"][0]["timeout_s"], 2);
    assert_eq!(bili["launchd"]["stop_timeout_s"], 330);
    assert_eq!(bili["launchd"]["throttle_s"], 15);

    // Defaults: workdir "." = the new home, AMS default on-failure policy and 1 s backoff.
    let kd = read_toml(&f.state().join("imported-ams/services/kaorou-daemon.toml"));
    assert_eq!(kd["exec"]["workdir"], format!("{h}/srv/var/kaorou-daemon"));
    assert_eq!(kd["launchd"]["stop_timeout_s"], 14400);
    assert!(kd.get("health").is_none_or(|x| x.as_array().is_some_and(|a| a.is_empty())));

    let ga = read_toml(&f.state().join("imported-ams/services/global-awareness.toml"));
    assert_eq!(ga["desired"], "stopped");
    assert_eq!(ga["launchd"]["restart"], "on-failure");

    // The secret value appears nowhere in the output or the declarations.
    let human = f.run(&["import-ams"]);
    assert!(human.status.success());
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("asr  IMPORTED") && text.contains("retired (not imported)"), "{text}");
    assert!(!text.contains(SECRET_VALUE) && !v.to_string().contains(SECRET_VALUE));
    for e in std::fs::read_dir(f.state().join("imported-ams/services")).unwrap() {
        assert!(!std::fs::read_to_string(e.unwrap().path()).unwrap().contains(SECRET_VALUE));
    }

    // --copy-secrets: file to file, 0600, identical content.
    assert!(f.run(&["import-ams", "--copy-secrets"]).status.success());
    let dst = f.state().join("secrets/asr/ASR_TOKEN");
    assert_eq!(std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), SECRET_VALUE);
    let chk = f.run(&["secret", "check", "asr", "--local", "--json"]);
    assert!(chk.status.success(), "{}", String::from_utf8_lossy(&chk.stdout));
    let cv: Value = serde_json::from_slice(&chk.stdout).unwrap();
    assert_eq!(cv["missing"], json!([]));
    assert_eq!(cv["present"], json!(["ASR_TOKEN"]));
}

#[test]
fn import_ams_reports_unconvertible() {
    let f = Fixture::new("import-bad");
    write(&f.home.join("srv/.ams/services/web/service.toml"), "id = \"web\"\n[start]\nargv = [\"pnpm\", \"start\"]\n[runtime]\nkind = \"pnpm\"\n");
    write(&f.home.join("srv/.ams/services/auto/service.toml"), "id = \"auto\"\n[start]\nargv = [\"x\", \"${PORT_web}\"]\n[ports]\nweb = 0\n");
    write(&f.home.join("srv/.ams/services/typo/service.toml"), "id = \"typo\"\n[start]\nargv = [\"x\"]\nbogus = 1\n");
    let o = f.run(&["import-ams", "--json"]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["errors"], 3);
    let errs = |id: &str| v["services"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap()["errors"].to_string();
    assert!(errs("web").contains("pnpm"));
    assert!(errs("auto").contains("no allocated port"));
    assert!(errs("typo").contains("bogus"));
    assert!(!f.state().join("imported-ams/services/web.toml").exists());
}

const SKIP: &[&str] = &["--skip-check", "codesign"];

fn cut(f: &Fixture, extra: &[&str]) -> Output {
    let mut args = vec!["cutover-from-ams", "--offline", "--gate-timeout", "5"];
    args.extend_from_slice(SKIP);
    args.extend_from_slice(extra);
    f.run(&args)
}

fn out(o: &Output) -> String {
    format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn cutover_dry_run_changes_nothing() {
    let f = Fixture::new("dry");
    f.import();
    let o = cut(&f, &["--dry-run"]);
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("plan (dry run, nothing changed)"), "{text}");
    assert!(text.contains("ams ctl stop asr") && text.contains("ln -s"), "{text}");
    assert!(!f.state().join("cutover.json").exists());
    assert!(f.home.join("srv/.ams/services/asr/root").is_dir());
    assert!(!f.home.join("srv/var").exists());
    let calls = f.ams_calls();
    assert!(!calls.contains("stop"), "{calls}");
    let lc = std::fs::read_to_string(f.home.join("fakelaunchd/calls.log")).unwrap();
    assert!(!lc.contains("bootstrap") && !lc.contains("bootout"), "{lc}");
}

#[test]
fn cutover_full_run_then_rollback() {
    let f = Fixture::new("full");
    f.import();
    // bili-svc's health port has no responder: it must go back to AMS while the rest continue.
    let o = cut(&f, &[]);
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert_eq!(f.phase("asr"), "done", "{text}");
    assert_eq!(f.phase("kaorou-daemon"), "done");
    assert_eq!(f.phase("global-awareness"), "done");
    assert_eq!(f.phase("bili-svc"), "returned_to_ams", "{text}");
    // bili-svc is back: real root dir, AMS running it, no launchd job.
    assert!(!std::fs::symlink_metadata(f.home.join("srv/.ams/services/bili-svc/root")).unwrap().file_type().is_symlink());
    assert_eq!(f.ams_state("bili-svc"), "running");
    assert!(!f.job("app.lishuyu.service-manager.bili-svc"));
    // The supervisor keeps running because a service is still on AMS.
    assert!(f.job("app.lishuyu.ams"));
    // Early stops for the window.
    assert_eq!(f.ams_state("service-ops"), "stopped");
    assert_eq!(f.ams_state("ams-watch"), "stopped");

    // asr: root moved with a symlink, secrets copied, launch.json + plist written, job loaded.
    let old = f.home.join("srv/.ams/services/asr/root");
    let new = f.home.join("srv/var/asr");
    assert_eq!(std::fs::read_link(&old).unwrap(), new);
    assert_eq!(std::fs::read_to_string(new.join("data/marker")).unwrap(), "asr");
    assert_eq!(std::fs::read_to_string(f.state().join("secrets/asr/ASR_TOKEN")).unwrap(), SECRET_VALUE);
    let lj: Value = serde_json::from_slice(&std::fs::read(f.state().join("services/asr/launch.json")).unwrap()).unwrap();
    assert_eq!(lj["env"]["HOME"], new.display().to_string());
    assert_eq!(lj["stop_timeout_s"], 20);
    let plist = std::fs::read_to_string(f.home.join("Library/LaunchAgents/app.lishuyu.service-manager.asr.plist")).unwrap();
    assert!(plist.contains(&f.home.join("srv/bin/service-manager").display().to_string()));
    assert!(f.job("app.lishuyu.service-manager.asr"));
    assert!(f.job("app.lishuyu.service-manager.kaorou-daemon"));
    // desired=stopped: plist written, not loaded.
    assert!(!f.job("app.lishuyu.service-manager.global-awareness"));
    assert!(!text.contains(SECRET_VALUE));

    // Serve bili-svc too and retry just it.
    f.serve_when_loaded("app.lishuyu.service-manager.bili-svc", f.port_bili, "/healthz");
    let o = cut(&f, &["--only", "bili-svc"]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(f.phase("bili-svc"), "done");
    assert!(f.job("app.lishuyu.ams"), "--only never stops the supervisor");

    // A full run now only finishes: stops the AMS supervisor and parks its plists.
    let o = cut(&f, &[]);
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(!f.job("app.lishuyu.ams") && !f.job("app.lishuyu.ams-watch"));
    assert!(!f.home.join("Library/LaunchAgents/app.lishuyu.ams.plist").exists());
    assert!(f.home.join("srv/.ams-cutover-archive/app.lishuyu.ams.plist").exists());
    let j = f.journal();
    assert!(j["supervisor"]["delete_after"].is_string());
    assert!(j["finished_at"].is_string());
    let again = cut(&f, &[]);
    assert!(again.status.success() && out(&again).contains("already finished"), "{}", out(&again));
    let stops = f.ams_calls().lines().filter(|l| *l == "stop asr").count();
    assert_eq!(stops, 1, "asr was stopped once");

    // Partial rollback is refused while the supervisor is stopped.
    let o = cut(&f, &["--rollback", "--only", "asr"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).contains("partial rollback"));

    // Rollback dry run changes nothing.
    let o = cut(&f, &["--rollback", "--dry-run"]);
    assert!(o.status.success() && out(&o).contains("rollback plan"), "{}", out(&o));
    assert!(f.job("app.lishuyu.service-manager.asr"));

    // Full rollback.
    let o = cut(&f, &["--rollback"]);
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    for id in ["asr", "bili-svc", "kaorou-daemon", "global-awareness"] {
        assert_eq!(f.phase(id), "rolled_back", "{id}: {text}");
        assert!(!f.job(&format!("app.lishuyu.service-manager.{id}")));
        assert!(!f.home.join(format!("Library/LaunchAgents/app.lishuyu.service-manager.{id}.plist")).exists());
    }
    assert!(std::fs::symlink_metadata(&old).unwrap().is_dir());
    assert_eq!(std::fs::read_to_string(old.join("data/marker")).unwrap(), "asr");
    assert!(!new.exists());
    assert!(!f.state().join("secrets/asr/ASR_TOKEN").exists(), "copied secrets are removed");
    assert!(f.home.join("Library/LaunchAgents/app.lishuyu.ams.plist").exists());
    assert!(f.job("app.lishuyu.ams") && f.job("app.lishuyu.ams-watch"));
    assert!(f.journal()["rollback_finished_at"].is_string());
}

#[test]
fn cutover_resumes_after_interruption() {
    let f = Fixture::new("resume");
    f.import();
    let mut c = f.cmd(&["cutover-from-ams", "--offline", "--gate-timeout", "5", "--skip-check", "codesign", "--only", "asr,kaorou-daemon"]);
    c.env("SERVICE_MANAGER_CUTOVER_CRASH_AFTER", "asr:root_moved");
    let o = c.output().unwrap();
    assert_eq!(o.status.code(), Some(99), "{}", out(&o));
    assert_eq!(f.phase("asr"), "root_moved");
    assert!(std::fs::symlink_metadata(f.home.join("srv/.ams/services/asr/root")).unwrap().file_type().is_symlink());

    let o = cut(&f, &["--only", "asr,kaorou-daemon"]);
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("resuming"), "{text}");
    assert_eq!(f.phase("asr"), "done");
    assert_eq!(f.phase("kaorou-daemon"), "done");
    assert_eq!(f.ams_calls().lines().filter(|l| *l == "stop asr").count(), 1);
    assert_eq!(std::fs::read_to_string(f.home.join("srv/var/asr/data/marker")).unwrap(), "asr");

    // Partial rollback of one service while the supervisor runs: AMS starts it again.
    let o = cut(&f, &["--rollback", "--only", "asr"]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(f.phase("asr"), "rolled_back");
    assert_eq!(f.ams_state("asr"), "running");
    assert_eq!(f.phase("kaorou-daemon"), "done");
}

#[test]
fn cutover_preflight_blocks_on_problems() {
    let f = Fixture::new("preflight");
    f.import();
    std::fs::remove_file(f.home.join("srv/.ams/secrets/asr/ASR_TOKEN")).unwrap();
    std::fs::create_dir_all(f.home.join("srv/var/kaorou-daemon")).unwrap();
    let o = cut(&f, &[]);
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert!(text.contains("asr/ASR_TOKEN") && text.contains("already exists") && text.contains("nothing was changed"), "{text}");
    assert!(!f.ams_calls().contains("stop"));
}

// ------------------------------------------------------------------ hub mode against a stub

#[test]
fn cutover_through_stub_hub() {
    let f = Fixture::new("hub");
    f.import();
    std::fs::write(f.home.join("fakelaunchd/job.app.lishuyu.service-manager.agent"), "77\n").unwrap();
    let applied = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fl = f.home.join("fakelaunchd");
    let (port, _rt) = stub_hub(applied.clone(), fl);
    f.serve_when_loaded("app.lishuyu.service-manager.bili-svc", f.port_bili, "/healthz");
    let mut c = f.cmd(&["cutover-from-ams", "--gate-timeout", "5", "--skip-check", "codesign", "--json", "--hub", &format!("http://127.0.0.1:{port}")]);
    c.stdin(Stdio::null());
    let o = c.output().unwrap();
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    let summary: Value = serde_json::from_str(String::from_utf8_lossy(&o.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(summary["ok"], true);
    assert_eq!(summary["state"]["mode"], "hub");
    let bodies = applied.lock().unwrap();
    let ids: Vec<String> = bodies.iter().map(|b| b["services"][0]["id"].as_str().unwrap().to_string()).collect();
    // plan order first, the rest alphabetically
    assert_eq!(ids, vec!["asr", "bili-svc", "kaorou-daemon", "global-awareness"]);
    assert!(summary["state"]["silence_id"].is_string());
    assert!(!f.job("app.lishuyu.ams"));
}

/// Minimal hub: /v1/state, /v1/silences, /v1/apply (plays the agent by loading the fake launchd
/// job), DELETE /v1/services/<id>.
fn stub_hub(applied: Arc<Mutex<Vec<Value>>>, fl: PathBuf) -> (u16, std::thread::JoinHandle<()>) {
    use axum::extract::{Path as AxPath, State};
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    #[derive(Clone)]
    struct S {
        applied: Arc<Mutex<Vec<Value>>>,
        fl: PathBuf,
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let app = Router::new()
                .route("/v1/state", get(|| async { Json(json!({"nodes": [], "services": [], "alerts": []})) }))
                .route("/v1/silences", post(|| async { Json(json!({"id": "sil-1"})) }))
                .route(
                    "/v1/apply",
                    post(|State(s): State<S>, Json(body): Json<Value>| async move {
                        for svc in body["services"].as_array().unwrap() {
                            if svc["desired"] == "running" {
                                let label = format!("app.lishuyu.service-manager.{}", svc["id"].as_str().unwrap());
                                std::fs::write(s.fl.join(format!("job.{label}")), "5000\n").unwrap();
                            }
                        }
                        s.applied.lock().unwrap().push(body);
                        Json(json!({"changes": []}))
                    }),
                )
                .route(
                    "/v1/services/{id}",
                    delete(|State(s): State<S>, AxPath(id): AxPath<String>| async move {
                        let _ = std::fs::remove_file(s.fl.join(format!("job.app.lishuyu.service-manager.{id}")));
                        Json(json!({"ok": true}))
                    }),
                )
                .with_state(S { applied, fl });
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap().port()).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    (rx.recv().unwrap(), h)
}
