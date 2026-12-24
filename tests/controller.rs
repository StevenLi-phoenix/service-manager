//! `service-manager controller` against a fake hub.
//!
//! - `refuses_loose_token`: the token file must be 0600 and ours.
//! - `commands_against_fake_hub` (macOS): apply writes launch.json / secrets / plist correctly,
//!   secret check, logs tail+grep, processes, expired and rejected commands, pushes with frames,
//!   columns and a snapshot. launchctl is replaced by /usr/bin/true, so nothing is loaded.
//! - `failed_apply_is_retried` (macOS): a reload refused by `stop.pre` puts the previous plist
//!   back, so applying the same declaration again reloads instead of reporting "unchanged".
//! - `job_results_are_reported_after_stopping_an_unseen_run`, `job_results_are_reported_after_a_failed_restart`,
//!   `crash_after_a_failed_restart_is_reported`
//!   (macOS, fake launchctl): a stop/restart that sees no exit does not swallow the next one.
//! - `launchd_end_to_end` (macOS, #[ignore]): a real LaunchAgent with a temporary
//!   `app.lishuyu.service-manager.p1test.<rand>` label: start, restart, stop, remove.
//! - `scheduled_job_end_to_end` (macOS, #[ignore], ~2 min): a real job with `every_s = 60`: not run at load,
//!   run now, a failed run, and a run launchd starts and ends between two reconciles.
//!   Run with `cargo test --test controller -- --ignored`.

mod controller_util;

use std::time::Duration;

use controller_util::*;
#[cfg(target_os = "macos")]
use base64::Engine;
#[cfg(target_os = "macos")]
use serde_json::json;

#[test]
fn refuses_loose_token() {
    let hub = FakeHub::start();
    let a = Controller::prepare("loosetoken", &hub.url, "");
    let tok = a.state().join("token");
    std::fs::set_permissions(&tok, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let out = a.cmd().output().unwrap();
    assert_eq!(out.status.code(), Some(78), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("0600"));
}

#[cfg(target_os = "macos")]
#[test]
fn commands_against_fake_hub() {
    let hub = FakeHub::start();
    let mut a = Controller::prepare("cmds", &hub.url, "launchctl = \"/usr/bin/true\"\nbin = \"/opt/sm/service-manager\"\n");
    // Log files the Logs command will read.
    let logs = a.dir.join("logs/websvc");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("stdout.log"), "boot\nERR one\nfine\nERR two\nlast\n").unwrap();
    std::fs::write(logs.join("stderr.log"), "e1\n").unwrap();
    a.spawn();

    let b64 = base64::engine::general_purpose::STANDARD.encode("s3cret");
    hub.command(1, json!({"kind": "secret_set", "id": "websvc", "name": "API_TOKEN", "value_b64": b64}));
    let spec = json!({
        "id": "websvc", "node": "test", "runtime": "launchd", "desired": "stopped",
        "exec": {"argv": ["/bin/sh", "-c", "sleep 30"], "workdir": "/tmp", "env": {"PATH": "/usr/bin:/bin", "MODE": "x"}, "secrets": ["API_TOKEN", "OTHER"]},
        "launchd": {"restart": "on-failure", "throttle_s": 5, "stop_timeout_s": 33, "process_type": "Standard"},
        "stop": {"pre": ["/usr/bin/true"]},
    });
    hub.command(2, json!({"kind": "apply_service", "spec": spec, "revision": 4}));
    let r1 = hub.result(1, Duration::from_secs(10));
    assert_eq!(r1["status"], "ok", "{r1}");
    assert!(!r1.to_string().contains("s3cret"), "secret value echoed: {r1}");
    let r2 = hub.result(2, Duration::from_secs(10));
    assert_eq!(r2["status"], "ok", "{r2}");
    assert_eq!(r2["output"]["result"]["missing_secrets"], json!(["OTHER"]));

    // Files: launch.json 0600 with the declared fields, secrets 0600 in a 0700 dir, plist.
    let st = a.state();
    let lj = st.join("services/websvc/launch.json");
    assert_eq!(mode(&lj), 0o600);
    assert_eq!(mode(&st.join("services/websvc")), 0o700);
    let l: serde_json::Value = serde_json::from_slice(&std::fs::read(&lj).unwrap()).unwrap();
    assert_eq!(l, json!({"version": 1, "argv": ["/bin/sh", "-c", "sleep 30"], "workdir": "/tmp", "env": {"MODE": "x", "PATH": "/usr/bin:/bin"}, "secrets": ["API_TOKEN", "OTHER"], "stop_timeout_s": 33}));
    let sec = st.join("secrets/websvc/API_TOKEN");
    assert_eq!(std::fs::read_to_string(&sec).unwrap(), "s3cret");
    assert_eq!(mode(&sec), 0o600);
    assert_eq!(mode(&st.join("secrets/websvc")), 0o700);
    assert_eq!(mode(&st.join("secrets")), 0o700);
    let plist = std::fs::read_to_string(a.dir.join("LaunchAgents/app.lishuyu.service-manager.websvc.plist")).unwrap();
    assert!(plist.contains("<string>/opt/sm/service-manager</string>\n\t\t<string>launch</string>\n\t\t<string>websvc</string>"), "{plist}");
    assert!(plist.contains("<key>SuccessfulExit</key>\n\t\t<false/>"), "{plist}");
    assert!(plist.contains("<key>ExitTimeOut</key>\n\t<integer>33</integer>"), "{plist}");
    assert!(plist.contains("<key>ThrottleInterval</key>\n\t<integer>5</integer>"), "{plist}");
    assert!(plist.contains(&format!("<key>SERVICE_MANAGER_STATE_DIR</key>\n\t\t<string>{}</string>", st.display())), "{plist}");
    assert!(plist.contains(&format!("{}/stderr.log", logs.display())), "{plist}");
    assert!(st.join("services/websvc/spec.json").exists(), "declaration cached");
    assert!(!plist.contains("s3cret") && !std::fs::read_to_string(&lj).unwrap().contains("s3cret"));

    // Applying the same declaration again changes nothing.
    hub.command(3, json!({"kind": "apply_service", "spec": spec, "revision": 4}));
    let r3 = hub.result(3, Duration::from_secs(10));
    assert_eq!(r3["output"]["result"]["plist_changed"], false, "{r3}");
    assert_eq!(r3["output"]["result"]["launch_json_changed"], false, "{r3}");

    hub.command(4, json!({"kind": "secret_check", "id": "websvc"}));
    let r4 = hub.result(4, Duration::from_secs(10));
    assert_eq!(r4["output"]["present"], json!(["API_TOKEN"]), "{r4}");
    assert_eq!(r4["output"]["missing"], json!(["OTHER"]), "{r4}");
    assert!(!r4.to_string().contains("s3cret"));

    hub.command(5, json!({"kind": "logs", "id": "websvc", "tail": 1, "since_ms": null, "grep": "ERR", "max_bytes": 4096}));
    let r5 = hub.result(5, Duration::from_secs(10));
    assert_eq!(r5["output"]["streams"]["stdout"], json!(["ERR two"]), "{r5}");
    hub.command(6, json!({"kind": "logs", "id": "websvc", "tail": 3, "since_ms": null, "grep": null, "max_bytes": 4096}));
    let r6 = hub.result(6, Duration::from_secs(10));
    assert_eq!(r6["output"]["streams"]["stdout"], json!(["fine", "ERR two", "last"]), "{r6}");
    assert_eq!(r6["output"]["streams"]["stderr"], json!(["e1"]), "{r6}");

    hub.command(7, json!({"kind": "start", "id": "websvc", "expires_at_ms": now_ms() - 1000}));
    assert_eq!(hub.result(7, Duration::from_secs(10))["status"], "expired");

    let mut other = spec.clone();
    other["node"] = json!("elsewhere");
    hub.command(8, json!({"kind": "apply_service", "spec": other, "revision": 5}));
    assert_eq!(hub.result(8, Duration::from_secs(10))["status"], "rejected");

    hub.command(9, json!({"kind": "processes", "sort": "memory", "limit": 3}));
    let r9 = hub.result(9, Duration::from_secs(10));
    assert_eq!(r9["output"]["processes"].as_array().unwrap().len(), 3, "{r9}");

    hub.command(10, json!({"kind": "stop", "id": "websvc"}));
    assert_eq!(hub.result(10, Duration::from_secs(10))["status"], "ok");
    let mut refusing = spec.clone();
    refusing["stop"] = json!({"pre": ["/bin/sh", "-c", "echo busy: 2 jobs; exit 3"]});
    hub.command(11, json!({"kind": "apply_service", "spec": refusing, "revision": 6}));
    hub.result(11, Duration::from_secs(10));
    hub.command(12, json!({"kind": "restart", "id": "websvc"}));
    let r12 = hub.result(12, Duration::from_secs(10));
    assert_eq!(r12["status"], "rejected", "{r12}");
    assert!(r12["message"].as_str().unwrap().contains("busy: 2 jobs"), "{r12}");

    // Pushes: authenticated hello, frames with columns on the first frame, snapshot.
    hub.wait_pushes(3, Duration::from_secs(10));
    {
        let g = hub.st.lock().unwrap();
        assert_eq!(g.auth[0], "Bearer test-token");
        assert_eq!(g.hellos[0]["node"], "test");
        assert!(g.hellos[0]["capabilities"].as_array().is_some());
        let with_frames: Vec<&serde_json::Value> = g.pushes.iter().filter(|p| !p["frames"].as_array().unwrap().is_empty()).collect();
        assert!(with_frames[0]["frames"][0]["columns"].is_array(), "first frame after hello carries columns");
        let batches: Vec<u64> = g.pushes.iter().map(|p| p["batch"].as_u64().unwrap()).collect();
        assert!(batches.windows(2).all(|w| w[0] < w[1]), "batch numbers increase: {batches:?}");
        let last = g.pushes.iter().rev().find(|p| p["snapshot"].is_object()).unwrap();
        let svc = &last["snapshot"]["services"][0];
        assert_eq!(svc["id"], "websvc");
        assert_eq!(svc["desired"], "stopped");
        assert_eq!(svc["spec_revision"], 6);
    }
    // Restart of the controller: numbering continues and the cached declaration is still managed.
    let before = hub.st.lock().unwrap().pushes.iter().map(|p| p["batch"].as_u64().unwrap()).max().unwrap();
    let st = a.stop().unwrap();
    assert!(st.success(), "controller exit: {st:?}\n{}", a.log());
    let n = hub.st.lock().unwrap().pushes.len();
    a.spawn();
    hub.wait_pushes(n + 2, Duration::from_secs(10));
    let after = hub.st.lock().unwrap().pushes[n]["batch"].as_u64().unwrap();
    assert!(after > before, "batch {after} after restart must exceed {before}");
    assert!(a.log().contains("cached declarations: websvc"), "{}", a.log());
    let g = hub.st.lock().unwrap();
    assert!(g.pushes[n..].iter().any(|p| p["snapshot"]["services"][0]["id"] == "websvc"));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "loads a real LaunchAgent in gui/<uid>; run with --ignored"]
fn launchd_end_to_end() {
    let mut rnd = [0u8; 3];
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut rnd)).unwrap();
    let id = format!("t{}", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let prefix = "app.lishuyu.service-manager.p1test";
    let label = format!("{prefix}.{id}");
    let hub = FakeHub::start();
    let mut a = Controller::prepare(&format!("e2e-{id}"), &hub.url, &format!("label_prefix = \"{prefix}\"\nbin = \"{BIN}\"\n"));
    struct Cleanup(String, std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let uid = unsafe { libc::getuid() };
            let _ = std::process::Command::new("/bin/launchctl").args(["bootout", &format!("gui/{uid}/{}", self.0)]).output();
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let plist = a.dir.join(format!("LaunchAgents/{label}.plist"));
    let _cleanup = Cleanup(label.clone(), plist.clone());
    a.spawn();

    let spec = json!({
        "id": id, "node": "test", "runtime": "launchd",
        "exec": {"argv": ["/bin/sh", "-c", "echo started; sleep 30"], "env": {"PATH": "/usr/bin:/bin"}},
        "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 5, "process_type": "Standard"},
        "logs": {"gate": false},
    });
    hub.command(1, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    let r = hub.result(1, Duration::from_secs(20));
    assert_eq!(r["status"], "ok", "{r}\n{}", a.log());
    assert_eq!(r["output"]["result"]["action"], "bootstrapped", "{r}");
    let started = hub.wait_event("service.started", &id, Duration::from_secs(20));
    let pid1 = started["data"]["pid"].as_i64().unwrap();
    eprintln!("started pid {pid1}");

    hub.command(2, json!({"kind": "restart", "id": id}));
    let r = hub.result(2, Duration::from_secs(30));
    assert_eq!(r["status"], "ok", "{r}\n{}", a.log());
    let restarted = hub.wait_event("service.restarted", &id, Duration::from_secs(20));
    assert_eq!(restarted["data"]["cause"], "requested");
    let pid2 = restarted["data"]["pid"].as_i64().unwrap();
    assert_ne!(pid1, pid2);
    assert!(hub.events().iter().all(|e| e["type"] != "service.crashed"), "a requested restart is not a crash");

    // An unexpected exit: KeepAlive relaunches it, the controller reports crashed + restarted.
    unsafe { libc::kill(pid2 as i32, libc::SIGKILL) };
    let crashed = hub.wait_event("service.crashed", &id, Duration::from_secs(20));
    assert_eq!(crashed["data"]["signal"], 9);
    let t0 = std::time::Instant::now();
    loop {
        let n = hub.events().iter().filter(|e| e["type"] == "service.restarted" && e["service"] == id.as_str()).count();
        if n >= 2 {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "no keepalive restart after the crash\n{}", a.log());
        std::thread::sleep(Duration::from_millis(100));
    }

    hub.command(3, json!({"kind": "stop", "id": id}));
    let r = hub.result(3, Duration::from_secs(30));
    assert_eq!(r["status"], "ok", "{r}\n{}", a.log());
    hub.wait_event("service.stopped", &id, Duration::from_secs(20));
    let uid = unsafe { libc::getuid() };
    let print = std::process::Command::new("/bin/launchctl").args(["print", &format!("gui/{uid}/{label}")]).output().unwrap();
    assert!(!print.status.success(), "job still loaded after stop");

    hub.command(4, json!({"kind": "remove_service", "id": id}));
    let r = hub.result(4, Duration::from_secs(30));
    assert_eq!(r["status"], "ok", "{r}\n{}", a.log());
    assert!(!plist.exists(), "plist deleted on remove");
    let log = std::fs::read_to_string(a.dir.join(format!("logs/{id}/stdout.log"))).unwrap_or_default();
    assert!(log.contains("started"), "service stdout reached its log file: {log:?}");
    eprintln!("events: {:?}", hub.events().iter().filter(|e| e["service"] == id.as_str()).map(|e| e["type"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>());
}

#[test]
fn need_schema_resends_the_batch_with_columns() {
    let hub = FakeHub::start();
    hub.st.lock().unwrap().need_schema_once = true;
    let mut a = Controller::prepare("schema", &hub.url, "");
    a.spawn();
    hub.wait_pushes(3, Duration::from_secs(15));
    let g = hub.st.lock().unwrap();
    let first = g.pushes.iter().position(|p| !p["frames"].as_array().unwrap().is_empty()).unwrap();
    let (p0, p1) = (&g.pushes[first], &g.pushes[first + 1]);
    assert_eq!(p0["batch"], p1["batch"], "the unacked batch is sent again");
    assert!(p1["frames"][0]["columns"].is_array(), "resent with columns");
    assert_eq!(p1["frames"][0]["ts_ms"], p0["frames"][0]["ts_ms"]);
    assert!(g.pushes[first + 2]["batch"].as_u64() > p1["batch"].as_u64());
}

#[test]
fn spooled_batches_replay_in_order_after_a_hub_outage() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut a = Controller::prepare("replay", &format!("http://127.0.0.1:{port}"), "");
    a.spawn();
    std::thread::sleep(Duration::from_millis(3500));
    let spooled = std::fs::read_dir(a.state().join("spool")).unwrap().count();
    assert!(spooled >= 2, "segments + state written while the hub is down");
    let hub = FakeHub::start_on(port);
    hub.wait_pushes(5, Duration::from_secs(20));
    hub.wait_live_push(Duration::from_secs(30));
    let g = hub.st.lock().unwrap();
    let batches: Vec<u64> = g.pushes.iter().map(|p| p["batch"].as_u64().unwrap()).collect();
    assert_eq!(&batches[..3], &[1, 2, 3], "oldest first: {batches:?}");
    assert!(batches.windows(2).all(|w| w[0] < w[1]), "{batches:?}");
    assert_eq!(g.pushes[0]["replay"], true, "spooled batches are replays");
    assert!(g.pushes[0]["snapshot"].is_null(), "replays carry no stale snapshot");
    assert!(g.pushes[0]["frames"][0]["columns"].is_array(), "first frame after hello has columns");
    let first_live = g.pushes.iter().position(|p| p["replay"] == false).unwrap();
    assert!(g.pushes[first_live..].iter().all(|p| p["replay"] == false), "replays all come before live batches");
    let live = g.pushes.last().unwrap();
    assert!(live["snapshot"].is_object());
    assert!(a.log().contains("retrying in"), "{}", a.log());
}

#[cfg(target_os = "macos")]
#[test]
fn failed_apply_is_retried() {
    use std::os::unix::fs::PermissionsExt;
    let hub = FakeHub::start();
    let dir = std::env::temp_dir().join(format!("sm-fakelc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A loaded job whose pid is a real process; bootout kills it and unloads, bootstrap loads.
    let mut job = std::process::Command::new("/bin/sleep").arg("120").spawn().unwrap();
    std::fs::write(dir.join("pid"), job.id().to_string()).unwrap();
    let d = dir.display();
    let lc = dir.join("launchctl");
    std::fs::write(
        &lc,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n print) [ -f {d}/gone ] && exit 113; printf 'x = {{\\n\\tstate = running\\n\\tpid = %s\\n}}\\n' \"$(cat {d}/pid)\";;\n bootout) touch {d}/gone; kill \"$(cat {d}/pid)\" 2>/dev/null;;\n bootstrap) rm -f {d}/gone;;\nesac\nexit 0\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&lc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = Controller::prepare("retry", &hub.url, &format!("launchctl = \"{}\"\nbin = \"/opt/sm/service-manager\"\n", lc.display()));
    a.spawn();

    let spec = json!({
        "id": "websvc", "node": "test", "runtime": "launchd",
        "exec": {"argv": ["/bin/sh", "-c", "sleep 30"], "env": {"PATH": "/usr/bin:/bin"}},
        "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 2, "process_type": "Standard"},
        "stop": {"pre": ["/bin/sh", "-c", format!("test -f {d}/pre-ok")]},
    });
    // The plist changes, the drain precondition refuses: nothing may stay half-applied.
    hub.command(1, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    let r1 = hub.result(1, Duration::from_secs(20));
    assert_ne!(r1["status"], "ok", "{r1}\n{}", a.log());
    let plist = a.dir.join("LaunchAgents/app.lishuyu.service-manager.websvc.plist");
    assert!(!plist.exists(), "the new plist was left in place after a failed apply");

    // The precondition passes now: the same declaration must reload, not report "unchanged".
    std::fs::write(dir.join("pre-ok"), "").unwrap();
    hub.command(2, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    let r2 = hub.result(2, Duration::from_secs(30));
    assert_eq!(r2["status"], "ok", "{r2}\n{}", a.log());
    assert_eq!(r2["output"]["result"]["action"], "reloaded", "{r2}");
    assert!(plist.exists());
    let _ = job.kill();
    let _ = job.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "loads a real LaunchAgent (temporary label); takes about 2 minutes"]
fn scheduled_job_end_to_end() {
    let id = format!("j{:x}", std::process::id());
    let prefix = "app.lishuyu.service-manager.p1test";
    let label = format!("{prefix}.{id}");
    let hub = FakeHub::start();
    let mut a = Controller::prepare(&format!("job-{id}"), &hub.url, &format!("label_prefix = \"{prefix}\"\nbin = \"{BIN}\"\n"));
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let uid = unsafe { libc::getuid() };
            let _ = std::process::Command::new("/bin/launchctl").args(["bootout", &format!("gui/{uid}/{}", self.0)]).output();
        }
    }
    let _cleanup = Cleanup(label);
    a.spawn();
    let spec = |code: i32| {
        json!({
            "id": id, "node": "test", "runtime": "launchd",
            "exec": {"argv": ["/bin/sh", "-c", format!("echo run; echo why >&2; exit {code}")], "env": {"PATH": "/usr/bin:/bin"}},
            "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 5, "process_type": "Standard"},
            "schedule": {"every_s": 60, "max_age_s": 3600},
            "logs": {"gate": false},
        })
    };
    let count = |ty: &str| hub.events().iter().filter(|e| e["type"] == ty && e["service"] == id.as_str()).count();
    let status = || {
        let g = hub.st.lock().unwrap();
        g.pushes.iter().rev().find_map(|p| p["snapshot"]["services"].as_array()?.iter().find(|s| s["id"] == id.as_str()).cloned()).unwrap_or_default()
    };
    let wait_health = |want: &str| {
        let t0 = std::time::Instant::now();
        while status()["health"] != want {
            assert!(t0.elapsed() < Duration::from_secs(10), "health never became {want}: {}", status());
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    hub.command(1, json!({"kind": "apply_service", "spec": spec(0), "revision": 1}));
    let r = hub.result(1, Duration::from_secs(20));
    assert_eq!(r["output"]["result"]["action"], "scheduled", "{r}\n{}", a.log());
    assert_eq!(count("service.started") + count("job.succeeded"), 0, "loading a job must not run it");

    hub.command(2, json!({"kind": "start", "id": id}));
    let r = hub.result(2, Duration::from_secs(20));
    assert_eq!(r["status"], "ok", "{r}\n{}", a.log());
    let ok = hub.wait_event("job.succeeded", &id, Duration::from_secs(20));
    assert_eq!(ok["data"]["exit_code"], 0, "{ok}");
    wait_health("healthy");
    let st = status();
    assert_eq!(st["runtime_state"], "scheduled", "{st}");
    assert!(st["last_success_ms"].is_i64(), "{st}");

    // Only argv changes: the loaded schedule stays, the next run (launchd's own) uses it and fails.
    hub.command(3, json!({"kind": "apply_service", "spec": spec(3), "revision": 2}));
    let r = hub.result(3, Duration::from_secs(20));
    assert_eq!(r["output"]["result"]["action"], "updated for the next run", "{r}\n{}", a.log());
    let bad = hub.wait_event("job.failed", &id, Duration::from_secs(150));
    assert_eq!(bad["data"]["exit_code"], 3, "{bad}");
    assert!(bad["data"]["untrusted"]["last_stderr"].as_str().unwrap().contains("why"), "{bad}");
    wait_health("unhealthy");
    assert_eq!(count("service.crashed") + count("service.crash_loop"), 0, "a failed run is not a crash");

    hub.command(4, json!({"kind": "stop", "id": id}));
    assert_eq!(hub.result(4, Duration::from_secs(20))["status"], "ok", "{}", a.log());
    hub.wait_event("job.disabled", &id, Duration::from_secs(10));
    hub.command(5, json!({"kind": "remove_service", "id": id}));
    assert_eq!(hub.result(5, Duration::from_secs(20))["status"], "ok", "{}", a.log());
}

/// Fake launchctl for one job `<id>`: state in files under `d` (`pid` = a running launch, `runs`,
/// `gone` = not loaded; with `kill-fails`, `kill` answers like launchd does without a process; with
/// `kickstart-fails`, `kickstart` errors).
/// kickstart runs the real `launch` of the job to its end, like a run shorter than a poll.
#[cfg(target_os = "macos")]
fn fake_job_launchctl(name: &str, id: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("sm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gone"), "").unwrap();
    std::fs::write(dir.join("runs"), "0").unwrap();
    let d = dir.display();
    let lc = dir.join("launchctl");
    let script = format!(
        r#"#!/bin/sh
alive() {{ [ -s {d}/pid ] && kill -0 "$(cat {d}/pid)" 2>/dev/null; }}
case "$1" in
 print) [ -f {d}/gone ] && exit 113
  printf 'x = {{\n\tstate = x\n\truns = %s\n' "$(cat {d}/runs)"
  alive && printf '\tpid = %s\n' "$(cat {d}/pid)"
  printf '}}\n';;
 list) printf 'PID\tStatus\tLabel\n'; [ -f {d}/gone ] || printf '%s\t0\tapp.lishuyu.service-manager.{id}\n' "$(alive && cat {d}/pid || echo -)";;
 bootout) touch {d}/gone; alive && kill "$(cat {d}/pid)";;
 bootstrap) rm -f {d}/gone {d}/pid; echo 0 > {d}/runs;;
 kill) [ -f {d}/kill-fails ] && {{ echo 'No process to signal.' >&2; exit 3; }}; alive && kill "$(cat {d}/pid)";;
 kickstart) [ -f {d}/kickstart-fails ] && {{ echo 'injected' >&2; exit 5; }}; SERVICE_MANAGER_STATE_DIR="$(cat {d}/state)" {BIN} launch {id} 2>/dev/null
  echo $(($(cat {d}/runs) + 1)) > {d}/runs;;
esac
exit 0
"#
    );
    std::fs::write(&lc, script).unwrap();
    std::fs::set_permissions(&lc, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, lc)
}

#[cfg(target_os = "macos")]
#[test]
fn job_results_are_reported_after_stopping_an_unseen_run() {
    let hub = FakeHub::start();
    let (dir, lc) = fake_job_launchctl("unseen", "backup");
    let mut a = Controller::prepare("unseen", &hub.url, &format!("launchctl = \"{}\"\nbin = \"{BIN}\"\n", lc.display()));
    std::fs::write(dir.join("state"), a.state().display().to_string()).unwrap();
    a.spawn();
    let spec = json!({
        "id": "backup", "node": "test", "runtime": "launchd",
        "exec": {"argv": ["/bin/sh", "-c", "exit 3"], "env": {"PATH": "/usr/bin:/bin"}},
        "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 2, "process_type": "Standard"},
        "schedule": {"every_s": 3600},
        "logs": {"gate": false},
    });
    hub.command(1, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    assert_eq!(hub.result(1, Duration::from_secs(20))["output"]["result"]["action"], "scheduled", "{}", a.log());

    // launchd starts a run; it is stopped before the 60 s reconcile has seen its pid.
    let mut run = std::process::Command::new("/bin/sleep").arg("120").spawn().unwrap();
    std::fs::write(dir.join("pid"), run.id().to_string()).unwrap();
    let started_ms = now_ms();
    let svc = a.state().join("services/backup");
    let killed = json!({"launch_pid": run.id(), "started_ms": started_ms, "ended_ms": started_ms + 1, "code": null, "signal": 15, "error": null});
    std::fs::write(svc.join("last_run.json"), killed.to_string()).unwrap(); // what `launch` leaves when stopped
    let reaper = std::thread::spawn(move || run.wait());
    hub.command(2, json!({"kind": "stop", "id": "backup"}));
    assert_eq!(hub.result(2, Duration::from_secs(20))["status"], "ok", "{}", a.log());
    let _ = reaper.join();
    let obs: serde_json::Value = serde_json::from_slice(&std::fs::read(svc.join("observed.json")).unwrap()).unwrap();
    assert_eq!(obs["job"]["last_run_ms"], started_ms, "the stopped run counts as handled, not as a failure to report: {obs}");

    // Enabled again; from here on launchd runs it on its own and it fails between two reconciles.
    hub.command(3, json!({"kind": "apply_service", "spec": spec, "revision": 2}));
    assert_eq!(hub.result(3, Duration::from_secs(20))["output"]["result"]["action"], "scheduled", "{}", a.log());
    assert!(std::process::Command::new(&lc).args(["kickstart", "x"]).status().unwrap().success());
    let failed = hub.wait_event("job.failed", "backup", Duration::from_secs(80));
    assert_eq!(failed["data"]["exit_code"], 3, "{failed}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
#[test]
fn job_results_are_reported_after_a_failed_restart() {
    let hub = FakeHub::start();
    let (dir, lc) = fake_job_launchctl("ksfail", "backup");
    let mut a = Controller::prepare("ksfail", &hub.url, &format!("launchctl = \"{}\"\nbin = \"{BIN}\"\n", lc.display()));
    std::fs::write(dir.join("state"), a.state().display().to_string()).unwrap();
    a.spawn();
    let spec = json!({
        "id": "backup", "node": "test", "runtime": "launchd",
        "exec": {"argv": ["/bin/sh", "-c", "exit 3"], "env": {"PATH": "/usr/bin:/bin"}},
        "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 2, "process_type": "Standard"},
        "schedule": {"every_s": 3600},
        "logs": {"gate": false},
    });
    hub.command(1, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    assert_eq!(hub.result(1, Duration::from_secs(20))["status"], "ok", "{}", a.log());

    // The running run is ended for the restart, then launchd refuses to start the new one.
    let mut run = std::process::Command::new("/bin/sleep").arg("120").spawn().unwrap();
    std::fs::write(dir.join("pid"), run.id().to_string()).unwrap();
    std::fs::write(dir.join("kickstart-fails"), "").unwrap();
    let reaper = std::thread::spawn(move || run.wait());
    hub.command(2, json!({"kind": "restart", "id": "backup"}));
    assert_eq!(hub.result(2, Duration::from_secs(30))["status"], "error", "{}", a.log());
    let _ = reaper.join();
    std::fs::remove_file(dir.join("kickstart-fails")).unwrap();

    assert!(std::process::Command::new(&lc).args(["kickstart", "x"]).status().unwrap().success());
    let failed = hub.wait_event("job.failed", "backup", Duration::from_secs(80));
    assert_eq!(failed["data"]["exit_code"], 3, "{failed}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
#[test]
fn crash_after_a_failed_restart_is_reported() {
    let hub = FakeHub::start();
    let (dir, lc) = fake_job_launchctl("killfail", "websvc");
    let mut a = Controller::prepare("killfail", &hub.url, &format!("launchctl = \"{}\"\nbin = \"{BIN}\"\n", lc.display()));
    a.spawn();
    let spec = json!({
        "id": "websvc", "node": "test", "runtime": "launchd",
        "exec": {"argv": ["/bin/sleep", "120"], "env": {"PATH": "/usr/bin:/bin"}},
        "launchd": {"restart": "always", "throttle_s": 1, "stop_timeout_s": 2, "process_type": "Standard"},
        "logs": {"gate": false},
    });
    let mut run = std::process::Command::new("/bin/sleep").arg("120").spawn().unwrap();
    let pid = run.id();
    // The fake bootstrap clears `pid`; put the running process back while apply waits for it.
    hub.command(1, json!({"kind": "apply_service", "spec": spec, "revision": 1}));
    std::thread::sleep(Duration::from_secs(1));
    std::fs::write(dir.join("pid"), pid.to_string()).unwrap();
    assert_eq!(hub.result(1, Duration::from_secs(20))["status"], "ok", "{}", a.log());
    hub.wait_event("service.started", "websvc", Duration::from_secs(20));

    std::fs::write(dir.join("kill-fails"), "").unwrap();
    hub.command(2, json!({"kind": "restart", "id": "websvc"}));
    assert_eq!(hub.result(2, Duration::from_secs(20))["status"], "error", "{}", a.log());

    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    let _ = run.wait();
    let crashed = hub.wait_event("service.crashed", "websvc", Duration::from_secs(10));
    assert_eq!(crashed["data"]["signal"], 9, "{crashed}");
    let _ = std::fs::remove_dir_all(&dir);
}
