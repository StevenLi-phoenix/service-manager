//! `service-manager cutover-from-ams [--dry-run] [--only ID,...] [--rollback] [--offline]`
//! (plan.md "切换" steps 1–5, rollback, 14-day retention).
//!
//! Per service, in plan order, each step recorded in `<state>/cutover.json` before the next one
//! starts, so an interrupted run resumes where it stopped:
//!   pending → ams_stopped (`ams ctl stop`, wait for exit, wait for its ports to be free)
//!           → root_moved (`<ams-state>/services/<id>/root` renamed to `~/srv/var/<id>`, symlink left)
//!           → secrets_copied (AMS secret files copied by name into service-manager's store)
//!           → applied (hub: `POST /v1/apply`, the controller bootstraps the LaunchAgent;
//!                      `--offline`: launch.json + plist written here and `launchctl bootstrap`)
//!           → done (job running + health gate: grace, then 3 consecutive passing probes)
//! A service that fails a step after `pending` goes back to AMS on its own (service-manager side
//! removed, root and secrets restored, `ams ctl start`) and is marked `returned_to_ams`; the rest
//! continue. Retry it later with `--only <id>`.
//! Before the first service: a maintenance silence on the node (hub mode) and `ams ctl stop` of
//! service-ops (DSH must not operate mini during the window) and ams-watch (it would restart
//! orm-tile-cache / openwrt-dsh-watch under AMS). After the last one, if every service of the full
//! plan is done: the AMS LaunchAgents (`app.lishuyu.ams`, `app.lishuyu.ams-watch`) are booted out
//! and their plists parked in `~/srv/.ams-cutover-archive/` for 14 days. AMS code, declarations,
//! secrets, the tcc-host launcher and its FDA grant stay untouched.
//! `--rollback` walks the journal backwards and restores AMS.
//!
//! Test hooks (never needed in production): `SERVICE_MANAGER_CUTOVER_CRASH_AFTER=<id>:<phase>`
//! exits with status 99 right after that phase is journaled; `SERVICE_MANAGER_CUTOVER_POLL_MS`
//! sets the probe interval (default 1000).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::ams::{ordered, spec_ports};
use super::launchd::{self, Job};
use super::{usage, write_atomic, Layout};
use crate::ctl::commands::load_decls;
use crate::ctl::config::Hub;
use crate::ctl::doctor::{self, Check};
use crate::ctl::{parse_args, CtlError};
use crate::model::spec::{Desired, HealthCheck, ServiceSpec};
use crate::util::{now_ms, rfc3339, DEBUG, WARN};

/// LaunchAgents of the AMS supervisor and the LaunchAgent ams-watch (`--ams-labels` overrides,
/// e.g. for a rehearsal against a stand-in harness).
const AMS_LABELS: &str = "app.lishuyu.ams,app.lishuyu.ams-watch";
const EARLY_STOP: &[&str] = &["service-ops", "ams-watch"];
const RETENTION_DAYS: i64 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Pending,
    AmsStopped,
    RootMoved,
    SecretsCopied,
    Applied,
    Done,
    ReturnedToAms,
    RolledBack,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Pending => "pending",
            Phase::AmsStopped => "ams_stopped",
            Phase::RootMoved => "root_moved",
            Phase::SecretsCopied => "secrets_copied",
            Phase::Applied => "applied",
            Phase::Done => "done",
            Phase::ReturnedToAms => "returned_to_ams",
            Phase::RolledBack => "rolled_back",
        }
    }
    /// The service-manager side may exist (apply was at least attempted).
    fn sm_side(self) -> bool {
        matches!(self, Phase::SecretsCopied | Phase::Applied | Phase::Done)
    }
    fn in_flight(self) -> bool {
        matches!(self, Phase::AmsStopped | Phase::RootMoved | Phase::SecretsCopied | Phase::Applied | Phase::Done)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub desired: String,
    pub phase: Phase,
    #[serde(default)]
    pub root_moved: bool,
    #[serde(default)]
    pub created_secrets: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub log: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Archived {
    pub label: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Supervisor {
    pub stopped: bool,
    pub stopped_at: Option<String>,
    /// AMS code, declarations, secrets and the tcc-host launcher may be deleted after this.
    pub delete_after: Option<String>,
    pub archived: Vec<Archived>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    /// hub | offline
    pub mode: String,
    pub node: String,
    pub ams_state: String,
    pub var_root: String,
    pub decls: String,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub early_stopped: Vec<String>,
    #[serde(default)]
    pub silence_id: Option<String>,
    pub services: Vec<Entry>,
    #[serde(default)]
    pub supervisor: Supervisor,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub rollback_started_at: Option<String>,
    #[serde(default)]
    pub rollback_finished_at: Option<String>,
}

struct Opts {
    dry: bool,
    json: bool,
    rollback: bool,
    offline: bool,
    only: Option<Vec<String>>,
    node: String,
    prefix: String,
    decls: PathBuf,
    skip: BTreeSet<String>,
    gate_timeout: Duration,
    poll: Duration,
    ams_labels: Vec<String>,
}

struct Cut {
    o: Opts,
    l: Layout,
    hub: Option<Hub>,
    j: Journal,
    jpath: PathBuf,
    specs: BTreeMap<String, ServiceSpec>,
}

pub fn main(p: &mut lexopt::Parser) -> Result<i32, CtlError> {
    let a = parse_args(
        p,
        &["ams-state", "ams-bin", "decls", "only", "node", "label-prefix", "gate-timeout", "skip-check", "ams-labels"],
        &["dry-run", "rollback", "offline"],
    )?;
    if !a.pos.is_empty() {
        return Err(usage(format!("cutover-from-ams takes no positional arguments (got {:?})", a.pos)));
    }
    let l = Layout::new(a.val("ams-state"), a.val("ams-bin"));
    let only = a.val("only").map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
    let skip: BTreeSet<String> = a.vals("skip-check").iter().flat_map(|s| s.split(',').map(|x| x.trim().to_string())).collect();
    for s in &skip {
        if !["codesign", "fda", "controller", "ports"].contains(&s.as_str()) {
            return Err(usage(format!("--skip-check {s:?}: expected codesign, fda, controller or ports")));
        }
    }
    let o = Opts {
        dry: a.flag("dry-run"),
        json: a.json(),
        rollback: a.flag("rollback"),
        offline: a.flag("offline"),
        only,
        node: a.val("node").unwrap_or("mini").to_string(),
        prefix: a.val("label-prefix").unwrap_or("app.lishuyu").to_string(),
        decls: a.val("decls").map(super::expand_tilde).unwrap_or_else(|| l.default_decls()),
        skip,
        gate_timeout: Duration::from_secs(a.num::<u64>("gate-timeout")?.unwrap_or(120)),
        ams_labels: a.val("ams-labels").unwrap_or(AMS_LABELS).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        poll: Duration::from_millis(std::env::var("SERVICE_MANAGER_CUTOVER_POLL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000)),
    };
    let hub = if o.offline {
        None
    } else {
        Some(Hub::connect(&a).map_err(|e| match e {
            CtlError::Usage(m) => CtlError::Usage(format!("{m}; or pass --offline to apply locally without the hub")),
            other => other,
        })?)
    };
    let jpath = l.state.join("cutover.json");
    let existing = read_journal(&jpath)?;
    let mut c = Cut {
        j: existing.clone().unwrap_or_else(|| new_journal(&o, &l)),
        o,
        l,
        hub,
        jpath,
        specs: BTreeMap::new(),
    };
    if c.o.rollback {
        if existing.is_none() {
            return Err(CtlError::failed(format!("no journal at {}: nothing to roll back", c.jpath.display()), "rollback only reverses what cutover-from-ams recorded"));
        }
        return c.rollback();
    }
    c.cutover(existing.is_some())
}

fn new_journal(o: &Opts, l: &Layout) -> Journal {
    let now = rfc3339(now_ms());
    Journal {
        version: 1,
        mode: if o.offline { "offline".into() } else { "hub".into() },
        node: o.node.clone(),
        ams_state: l.ams_state.display().to_string(),
        var_root: l.var_root.display().to_string(),
        decls: o.decls.display().to_string(),
        started_at: now.clone(),
        updated_at: now,
        early_stopped: vec![],
        silence_id: None,
        services: vec![],
        supervisor: Supervisor::default(),
        finished_at: None,
        rollback_started_at: None,
        rollback_finished_at: None,
    }
}

fn read_journal(p: &Path) -> Result<Option<Journal>, CtlError> {
    match std::fs::read(p) {
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| CtlError::failed(format!("{}: {e}", p.display()), "the journal is corrupt; inspect it by hand before running again")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CtlError::failed(format!("{}: {e}", p.display()), "")),
    }
}

fn fail(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { name, status: "fail", detail: detail.into(), hint: hint.into() }
}
fn okc(name: &'static str, detail: impl Into<String>) -> Check {
    Check { name, status: "ok", detail: detail.into(), hint: String::new() }
}
fn warnc(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { name, status: "warn", detail: detail.into(), hint: hint.into() }
}

impl Cut {
    fn say(&self, msg: impl AsRef<str>) {
        crate::log!(DEBUG, "cutover", "{}", msg.as_ref());
        if self.o.json {
            eprintln!("{}", msg.as_ref());
        } else {
            println!("{}", msg.as_ref());
        }
    }

    fn save(&mut self) -> Result<(), CtlError> {
        if self.o.dry {
            return Ok(());
        }
        self.j.updated_at = rfc3339(now_ms());
        super::mkdir_mode(&self.l.state, 0o700).map_err(|e| CtlError::failed(e, ""))?;
        let data = serde_json::to_vec_pretty(&self.j).unwrap_or_default();
        write_atomic(&self.jpath, &data, 0o600).map_err(|e| CtlError::failed(format!("journal: {e}"), "the state directory must be writable"))
    }

    fn entry(&mut self, id: &str) -> &mut Entry {
        let i = self.j.services.iter().position(|e| e.id == id).expect("entry exists");
        &mut self.j.services[i]
    }

    fn note(&mut self, id: &str, msg: String) {
        self.say(format!("  {id}: {msg}"));
        let t = rfc3339(now_ms());
        self.entry(id).log.push(format!("{t} {msg}"));
    }

    fn set_phase(&mut self, id: &str, ph: Phase) -> Result<(), CtlError> {
        self.entry(id).phase = ph;
        self.save()?;
        if std::env::var("SERVICE_MANAGER_CUTOVER_CRASH_AFTER").ok().as_deref() == Some(&format!("{id}:{}", ph.name())) {
            eprintln!("cutover: test hook: exiting after {id}:{}", ph.name());
            std::process::exit(99);
        }
        Ok(())
    }

    fn label(&self, id: &str) -> String {
        launchd::service_label(&self.o.prefix, id)
    }

    fn load_specs(&mut self) -> Result<(), CtlError> {
        let dir = self.o.decls.join("services");
        let d = load_decls(&dir).map_err(|e| CtlError::failed(format!("declarations: {e}"), "run `service-manager import-ams` first (or pass --decls DIR)"))?;
        self.specs = d.services.into_iter().map(|s| (s.id.clone(), s)).collect();
        if let Some(only) = &self.o.only {
            for id in only {
                if !self.specs.contains_key(id) {
                    return Err(usage(format!("--only {id}: no declaration {}/{id}.toml", dir.display())));
                }
            }
        }
        Ok(())
    }

    fn plan(&self) -> Vec<String> {
        let ids: Vec<String> = self.specs.keys().filter(|id| self.o.only.as_ref().is_none_or(|o| o.contains(id))).cloned().collect();
        ordered(&ids)
    }

    // ------------------------------------------------------------------ AMS

    fn ams(&self, args: &[&str]) -> Result<Value, String> {
        let out = Command::new(&self.l.ams_bin)
            .arg("ctl")
            .args(args)
            .env("AMS_STATE_DIR", &self.l.ams_state)
            .output()
            .map_err(|e| format!("{}: {e}", self.l.ams_bin.display()))?;
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        if out.status.success() && v.get("ok").and_then(Value::as_bool) != Some(false) {
            return Ok(v);
        }
        let msg = v.get("error").map(|e| e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string())).unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).trim().to_string());
        Err(format!("ams ctl {}: exit {}: {msg}", args.join(" "), out.status.code().unwrap_or(-1)))
    }

    fn ams_status(&self) -> Result<BTreeMap<String, Value>, String> {
        let v = self.ams(&["status"])?;
        Ok(v.get("services").and_then(Value::as_object).map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default())
    }

    fn ams_running(st: &Value) -> bool {
        let s = st.get("status").and_then(Value::as_str).unwrap_or("");
        !(matches!(s, "stopped" | "failed") && st.get("pid").is_none_or(Value::is_null))
    }

    /// `ams ctl stop` and wait until the harness reports it stopped.
    fn ams_stop(&mut self, id: &str, timeout: Duration) -> Result<(), String> {
        match self.ams(&["stop", id]) {
            Ok(_) => {}
            Err(e) if e.contains("unknown") => {
                return Ok(()); // not loaded by the harness: nothing runs
            }
            Err(e) => return Err(e),
        }
        let t0 = Instant::now();
        loop {
            let st = self.ams_status()?;
            match st.get(id) {
                None => return Ok(()),
                Some(s) if !Self::ams_running(s) => return Ok(()),
                Some(_) if t0.elapsed() > timeout => return Err(format!("AMS did not stop {id} within {} s", timeout.as_secs())),
                Some(_) => std::thread::sleep(self.o.poll),
            }
        }
    }

    // ------------------------------------------------------------------ checks

    fn preflight(&self, plan: &[String]) -> Vec<Check> {
        let mut c = Vec::new();
        let sm = &self.l.sm_bin;
        if sm.is_file() {
            c.push(okc("binary", sm.display().to_string()));
        } else {
            c.push(fail("binary", format!("{} missing", sm.display()), "install it with deploy/install-macos.sh"));
        }
        if self.o.skip.contains("codesign") || !cfg!(target_os = "macos") {
            c.push(warnc("codesign", "skipped", ""));
        } else {
            match doctor::codesign_identity(sm) {
                Ok((id, team)) if id == doctor::IDENTIFIER && team == doctor::TEAM => c.push(okc("codesign", format!("{id} team {team}"))),
                Ok((id, team)) => c.push(fail("codesign", format!("identifier {id:?} team {team:?}"), "re-sign with the Developer ID identity (README); otherwise the FDA grant does not apply")),
                Err(e) => c.push(fail("codesign", e, "sign the binary (README)")),
            }
        }
        if self.o.skip.contains("fda") {
            c.push(warnc("fda", "skipped", ""));
        } else if self.o.dry {
            c.push(warnc("fda", "would run a one-shot launchd job `service-manager doctor --fda-probe`", ""));
        } else {
            c.push(self.fda_probe());
        }
        let controller = launchd::print(doctor::CONTROLLER_LABEL);
        if self.o.skip.contains("controller") {
            c.push(warnc("controller", "skipped", ""));
        } else {
            match (controller.pid(), self.o.offline) {
                (Some(pid), _) => c.push(okc("controller", format!("{} pid {pid}", doctor::CONTROLLER_LABEL))),
                (None, true) => c.push(warnc("controller", format!("{} not running (not needed with --offline)", doctor::CONTROLLER_LABEL), "")),
                (None, false) => c.push(fail("controller", format!("{} not running", doctor::CONTROLLER_LABEL), "start it (deploy/install-macos.sh) or use --offline")),
            }
        }
        match &self.hub {
            None => c.push(warnc("hub", "skipped (--offline): declarations are applied locally; `apply -f` them to the hub afterwards", "")),
            Some(h) => match h.get("/v1/state", &[]) {
                Ok(_) => c.push(okc("hub", h.client.base.display())),
                Err(e) => c.push(fail("hub", format!("{e:?}"), "fix the hub (service-manager doctor) or pass --offline")),
            },
        }
        let ams = self.ams_status();
        match &ams {
            Ok(m) => c.push(okc("ams", format!("{} services known to the harness", m.len()))),
            Err(e) => c.push(fail("ams", e.clone(), format!("the AMS harness must run for the cutover (AMS_STATE_DIR={})", self.l.ams_state.display()))),
        }
        let ams = ams.unwrap_or_default();
        // Declarations, secrets, roots, ports.
        let mut seen_ports: BTreeMap<u16, String> = BTreeMap::new();
        let (mut bad_decl, mut bad_sec, mut bad_root, mut bad_port) = (vec![], vec![], vec![], vec![]);
        let mut port_notes = vec![];
        for id in plan {
            let spec = &self.specs[id];
            let phase = self.j.services.iter().find(|e| &e.id == id).map(|e| e.phase).unwrap_or(Phase::Pending);
            if spec.node != self.o.node {
                bad_decl.push(format!("{id}: node {:?}, expected {:?}", spec.node, self.o.node));
            }
            if spec.desired == Desired::Running && phase == Phase::Pending && !ams.contains_key(id) {
                bad_decl.push(format!("{id}: not known to the AMS harness"));
            }
            if phase < Phase::SecretsCopied || phase == Phase::ReturnedToAms {
                for s in &spec.exec.secrets {
                    let f = self.l.ams_state.join("secrets").join(id).join(s);
                    if !std::fs::metadata(&f).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
                        bad_sec.push(format!("{id}/{s}"));
                    }
                }
            }
            if phase == Phase::Pending || phase == Phase::ReturnedToAms {
                let new = self.l.new_home(id);
                if std::fs::symlink_metadata(&new).is_ok() {
                    bad_root.push(format!("{id}: {} already exists", new.display()));
                }
            }
            for (name, port) in spec_ports(spec) {
                if let Some(other) = seen_ports.insert(port, id.clone()) {
                    bad_port.push(format!("{port} used by {other} and {id}"));
                    continue;
                }
                if spec.desired != Desired::Running || phase >= Phase::Applied {
                    continue;
                }
                if port_free(port) {
                    port_notes.push(format!("{id}:{name}={port} free"));
                } else if ams.get(id).is_some_and(Self::ams_running) {
                    port_notes.push(format!("{id}:{name}={port} held by AMS {id} (freed when it stops)"));
                } else {
                    bad_port.push(format!("{id}:{name}={port} is in use by something other than AMS {id}"));
                }
            }
        }
        c.push(if bad_decl.is_empty() {
            okc("declarations", format!("{} services from {}", plan.len(), self.o.decls.display()))
        } else {
            fail("declarations", bad_decl.join("; "), "re-run import-ams with the right --node, or fix the AMS side")
        });
        c.push(if bad_sec.is_empty() { okc("secrets", "every declared secret has a value in AMS") } else { fail("secrets", format!("missing: {}", bad_sec.join(", ")), "set them in AMS (`ams secret set`) first") });
        c.push(if bad_root.is_empty() { okc("roots", format!("{} free for the new homes", self.l.var_root.display())) } else { fail("roots", bad_root.join("; "), "move those directories away (they would be overwritten)") });
        c.push(if !bad_port.is_empty() {
            if self.o.skip.contains("ports") { warnc("ports", bad_port.join("; "), "skipped by --skip-check ports") } else { fail("ports", bad_port.join("; "), "find the holder with `lsof -nP -iTCP:<port> -sTCP:LISTEN`") }
        } else {
            okc("ports", if port_notes.is_empty() { "no ports".to_string() } else { port_notes.join(", ") })
        });
        c.push(warnc(
            "manual",
            "confirm by hand: DSH source token + subscription (test event → 202), notify fallback credential, DSH image with the CLI built, kaorou-daemon has no running job",
            "plan.md 切换 step 1",
        ));
        c
    }

    /// Runs `<sm_bin> doctor --fda-probe` as a one-shot LaunchAgent, so the answer is the grant
    /// of the installed binary itself (what services inherit), not of this terminal.
    fn fda_probe(&self) -> Check {
        let label = format!("{}.service-manager.fdaprobe", self.o.prefix);
        let dir = self.l.state.clone();
        if let Err(e) = super::mkdir_mode(&dir, 0o700) {
            return fail("fda", e, "");
        }
        let (plist, out, err) = (dir.join("fdaprobe.plist"), dir.join("fdaprobe.out"), dir.join("fdaprobe.err"));
        let _ = std::fs::remove_file(&out);
        let _ = launchd::bootout(&label);
        let argv = vec![self.l.sm_bin.display().to_string(), "doctor".into(), "--fda-probe".into()];
        if let Err(e) = write_atomic(&plist, launchd::oneshot_plist(&label, &argv, &out, &err).as_bytes(), 0o644) {
            return fail("fda", e, "");
        }
        if let Err(e) = launchd::bootstrap(&plist) {
            let _ = std::fs::remove_file(&plist);
            return fail("fda", e, "");
        }
        let t0 = Instant::now();
        let mut result = None;
        while t0.elapsed() < Duration::from_secs(15) {
            if let Ok(text) = std::fs::read_to_string(&out) {
                if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
                    result = Some(v);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = launchd::bootout(&label);
        let _ = std::fs::remove_file(&plist);
        match result {
            Some(v) if v.get("fda").and_then(Value::as_bool) == Some(true) => okc("fda", format!("{} has Full Disk Access", self.l.sm_bin.display())),
            Some(v) => fail(
                "fda",
                format!("{} lacks Full Disk Access ({})", self.l.sm_bin.display(), v.get("detail").and_then(Value::as_str).unwrap_or("")),
                format!("the user grants it once: System Settings → Privacy & Security → Full Disk Access → + {}", self.l.sm_bin.display()),
            ),
            None => fail("fda", format!("probe job wrote nothing to {} within 15 s", out.display()), format!("see {}", err.display())),
        }
    }

    // ------------------------------------------------------------------ cutover

    fn cutover(&mut self, resumed: bool) -> Result<i32, CtlError> {
        self.load_specs()?;
        if resumed && self.j.rollback_started_at.is_some() {
            if self.j.rollback_finished_at.is_none() {
                return Err(CtlError::failed("a rollback is in progress in the journal", "finish it with `cutover-from-ams --rollback`"));
            }
            // A finished rollback: archive that journal and start over.
            let old = self.jpath.with_extension(format!("json.{}", now_ms()));
            if !self.o.dry {
                std::fs::rename(&self.jpath, &old).map_err(|e| CtlError::failed(format!("{e}"), ""))?;
            }
            self.say(format!("previous cutover was rolled back; its journal is now {}", old.display()));
            self.j = new_journal(&self.o, &self.l);
        } else if resumed && self.j.finished_at.is_some() {
            self.say(format!("the cutover already finished at {}; nothing to do", self.j.finished_at.clone().unwrap_or_default()));
            return self.summary();
        } else if resumed {
            let want = if self.o.offline { "offline" } else { "hub" };
            if self.j.mode != want {
                return Err(usage(format!("the journal was started in {} mode; run again {} --offline", self.j.mode, if self.j.mode == "offline" { "with" } else { "without" })));
            }
            self.say(format!("resuming the cutover journaled in {} (started {})", self.jpath.display(), self.j.started_at));
        }
        let plan = self.plan();
        for id in &plan {
            let desired = if self.specs[id].desired == Desired::Running { "running" } else { "stopped" };
            match self.j.services.iter_mut().find(|e| &e.id == id) {
                None => self.j.services.push(Entry { id: id.clone(), desired: desired.into(), phase: Phase::Pending, root_moved: false, created_secrets: vec![], error: None, log: vec![] }),
                Some(e) if e.phase == Phase::ReturnedToAms && self.o.only.is_some() => {
                    // Explicit retry of a service that went back to AMS.
                    e.phase = Phase::Pending;
                    e.error = None;
                }
                Some(_) => {}
            }
        }
        let checks = self.preflight(&plan);
        let failed = checks.iter().any(|c| c.status == "fail");
        self.print_checks(&checks);
        if self.o.dry {
            self.print_plan(&plan);
            if self.o.json {
                println!("{}", json!({"dry_run": true, "ok": !failed, "preflight": checks, "plan": plan}));
            }
            return Ok(if failed { 1 } else { 0 });
        }
        if failed {
            return Err(CtlError::failed("preflight failed; nothing was changed", "fix the failing checks above (or --skip-check NAME for codesign/fda/controller/ports when you know why), then run again"));
        }
        self.save()?;
        self.window_start()?;
        for id in &plan {
            self.process(id)?;
        }
        let all_done = self.j.services.iter().all(|e| e.phase == Phase::Done);
        if self.o.only.is_none() && all_done {
            if !self.j.supervisor.stopped {
                self.stop_supervisor()?;
            }
            if self.j.finished_at.is_none() {
                self.j.finished_at = Some(rfc3339(now_ms()));
            }
            self.save()?;
        } else if !all_done {
            self.say("AMS supervisor keeps running: some services are still on AMS (see below)");
        } else {
            self.say("AMS supervisor keeps running: --only cutovers never stop it; run without --only to finish");
        }
        self.summary()
    }

    fn print_checks(&self, checks: &[Check]) {
        if self.o.json && !self.o.dry {
            for c in checks {
                eprintln!("preflight {} {}: {}", c.name, c.status, c.detail);
            }
            return;
        }
        if self.o.json {
            return;
        }
        println!("preflight:");
        for c in checks {
            println!("  {:<4} {:<12} {}", c.status, c.name, c.detail);
            if !c.hint.is_empty() && c.status != "ok" {
                println!("       {:<12} next: {}", "", c.hint);
            }
        }
    }

    fn print_plan(&self, plan: &[String]) {
        let mut lines = vec![];
        if self.hub.is_some() {
            lines.push(format!("hub: POST /v1/silences node={} 30m \"cutover-from-ams\"", self.o.node));
        }
        for s in EARLY_STOP {
            lines.push(format!("ams ctl stop {s}   (retired; stopped for the window)"));
        }
        for id in plan {
            let e = self.j.services.iter().find(|e| &e.id == id);
            let phase = e.map(|e| e.phase).unwrap_or(Phase::Pending);
            let spec = &self.specs[id];
            lines.push(format!("{id}  (journal: {}, desired {})", phase.name(), if spec.desired == Desired::Running { "running" } else { "stopped" }));
            if phase >= Phase::Done {
                continue;
            }
            let ports: Vec<String> = spec_ports(spec).iter().map(|(n, p)| format!("{n}={p}")).collect();
            if phase < Phase::AmsStopped || phase == Phase::ReturnedToAms {
                lines.push(format!("  ams ctl stop {id}; wait ≤ {} s for exit{}", spec.launchd.stop_timeout_s + 30, if ports.is_empty() { String::new() } else { format!("; wait for ports {} to be free", ports.join(",")) }));
            }
            if phase < Phase::RootMoved || phase == Phase::ReturnedToAms {
                lines.push(format!("  mv {} {} && ln -s {} {}", self.l.ams_root(id).display(), self.l.new_home(id).display(), self.l.new_home(id).display(), self.l.ams_root(id).display()));
            }
            if (phase < Phase::SecretsCopied || phase == Phase::ReturnedToAms) && !spec.exec.secrets.is_empty() {
                lines.push(format!("  copy secrets {} → {}", spec.exec.secrets.join(","), self.l.state.join("secrets").join(id).display()));
            }
            if self.hub.is_some() {
                lines.push(format!("  hub: POST /v1/apply {id} (controller bootstraps {})", self.label(id)));
            } else {
                lines.push(format!(
                    "  write {}/services/{id}/launch.json and {}/{}.plist; launchctl {}",
                    self.l.state.display(),
                    self.l.launch_agents.display(),
                    self.label(id),
                    if spec.desired == Desired::Running { "enable + bootstrap" } else { "(not loaded: desired stopped)" }
                ));
            }
            if spec.desired == Desired::Running {
                let h: Vec<String> = spec.health.iter().map(|h| format!("{} {}", h.kind, h.target.clone().unwrap_or_else(|| h.argv.join(" ")))).collect();
                lines.push(format!(
                    "  gate: job running, then {} (grace {} s, ≤ {} s)",
                    if h.is_empty() { "same pid for 3 probes".to_string() } else { format!("3 consecutive passes of {}", h.join(", ")) },
                    spec.health.iter().map(|h| h.start_grace_s).max().unwrap_or(0),
                    self.o.gate_timeout.as_secs()
                ));
            }
            lines.push("  on failure: undo the service-manager side, move the root back, ams ctl start (only this service)".into());
        }
        if self.o.only.is_none() {
            lines.push(format!(
                "when every service is done: launchctl bootout {}; park their plists in {} for {RETENTION_DAYS} days",
                self.o.ams_labels.join(" and "),
                self.l.archive.display()
            ));
        }
        if self.o.json {
            for l in &lines {
                eprintln!("{l}");
            }
        } else {
            println!("plan (dry run, nothing changed):");
            for l in &lines {
                println!("  {l}");
            }
        }
    }

    fn window_start(&mut self) -> Result<(), CtlError> {
        if let (Some(h), None) = (&self.hub, &self.j.silence_id) {
            let now = now_ms();
            let body = json!({"matchers": {"node": self.o.node}, "duration_s": 1800, "starts_at_ms": now, "ends_at_ms": now + 1_800_000, "reason": "cutover-from-ams"});
            match h.post("/v1/silences", &[], &body) {
                Ok(v) => {
                    self.j.silence_id = Some(v.get("id").map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| i.to_string())).unwrap_or_else(|| "?".into()));
                    self.say(format!("maintenance silence on {} for 30 min", self.o.node));
                }
                Err(e) => {
                    crate::log!(WARN, "cutover", "silence: {e:?}");
                    self.say(format!("warning: could not add the maintenance silence ({e:?}); alerts may fire during the window"));
                    self.j.silence_id = Some(String::new());
                }
            }
            self.save()?;
        }
        let status = self.ams_status().map_err(|e| CtlError::failed(e, "the AMS harness must be running"))?;
        for s in EARLY_STOP {
            if self.j.early_stopped.iter().any(|x| x == s) {
                continue;
            }
            if let Some(st) = status.get(*s) {
                if Self::ams_running(st) {
                    self.say(format!("stopping AMS service {s} for the window (retired)"));
                    self.ams_stop(s, Duration::from_secs(60)).map_err(|e| CtlError::failed(e, "stop it by hand, then run again"))?;
                }
                self.j.early_stopped.push(s.to_string());
                self.save()?;
            }
        }
        Ok(())
    }

    fn process(&mut self, id: &str) -> Result<(), CtlError> {
        let spec = self.specs[id].clone();
        let running = spec.desired == Desired::Running;
        if self.entry(id).phase == Phase::Pending {
            self.say(format!("{id}:"));
        }
        loop {
            let phase = self.entry(id).phase;
            let step: Result<Phase, String> = match phase {
                Phase::Pending => {
                    let to = Duration::from_secs(spec.launchd.stop_timeout_s as u64 + 30);
                    self.note(id, format!("ams ctl stop (waiting up to {} s)", to.as_secs()));
                    self.ams_stop(id, to).and_then(|_| if running { self.wait_ports_free(&spec, Duration::from_secs(30)) } else { Ok(()) }).map(|_| Phase::AmsStopped)
                }
                Phase::AmsStopped => self.move_root(id).map(|_| Phase::RootMoved),
                Phase::RootMoved => match super::copy_secrets(&self.l, id, &spec.exec.secrets) {
                    Ok(created) => {
                        if !spec.exec.secrets.is_empty() {
                            self.note(id, format!("copied secrets {}", spec.exec.secrets.join(",")));
                        }
                        let e = self.entry(id);
                        for c in created {
                            if !e.created_secrets.contains(&c) {
                                e.created_secrets.push(c);
                            }
                        }
                        Ok(Phase::SecretsCopied)
                    }
                    Err(e) => Err(e),
                },
                Phase::SecretsCopied => self.apply(&spec).map(|_| Phase::Applied),
                Phase::Applied => {
                    if running {
                        self.gate(&spec).map(|_| Phase::Done)
                    } else {
                        Ok(Phase::Done)
                    }
                }
                Phase::Done | Phase::ReturnedToAms | Phase::RolledBack => return Ok(()),
            };
            match step {
                Ok(next) => {
                    if next == Phase::Done {
                        self.note(id, "done".into());
                    }
                    self.set_phase(id, next)?;
                }
                Err(msg) => {
                    let step = match phase {
                        Phase::Pending => "ams stop",
                        Phase::AmsStopped => "root move",
                        Phase::RootMoved => "secret copy",
                        Phase::SecretsCopied => "apply",
                        _ => "health gate",
                    };
                    self.note(id, format!("FAILED in {step}: {msg}"));
                    self.entry(id).error = Some(msg.clone());
                    self.save()?;
                    return self.return_to_ams(id, &spec, phase, true);
                }
            }
        }
    }

    fn move_root(&mut self, id: &str) -> Result<(), String> {
        let old = self.l.ams_root(id);
        let new = self.l.new_home(id);
        super::mkdir_mode(&self.l.var_root, 0o755)?;
        match std::fs::symlink_metadata(&old) {
            Ok(m) if m.file_type().is_symlink() => {
                if std::fs::read_link(&old).ok().as_deref() == Some(new.as_path()) {
                    self.entry(id).root_moved = true;
                    return Ok(()); // done before an interruption
                }
                return Err(format!("{} is a symlink to somewhere else; inspect it", old.display()));
            }
            Ok(_) => {
                if std::fs::symlink_metadata(&new).is_ok() {
                    return Err(format!("{} already exists; move it away", new.display()));
                }
                std::fs::rename(&old, &new).map_err(|e| format!("mv {} {}: {e}", old.display(), new.display()))?;
                self.entry(id).root_moved = true;
                self.save().map_err(|e| format!("{e:?}"))?;
                std::os::unix::fs::symlink(&new, &old).map_err(|e| format!("ln -s {} {}: {e}", new.display(), old.display()))?;
                self.note(id, format!("root moved to {} (symlink left at {})", new.display(), old.display()));
            }
            Err(_) if self.entry(id).root_moved && new.is_dir() => {
                // Interrupted between the rename and the symlink.
                std::os::unix::fs::symlink(&new, &old).map_err(|e| format!("ln -s {} {}: {e}", new.display(), old.display()))?;
                self.note(id, format!("symlink {} restored after an interruption", old.display()));
            }
            Err(_) => {
                // AMS never created a root (the service never ran): just create the new home.
                super::mkdir_mode(&new, 0o750)?;
                self.note(id, format!("no AMS root; created {}", new.display()));
            }
        }
        Ok(())
    }

    fn restore_root(&mut self, id: &str) -> Result<(), String> {
        let old = self.l.ams_root(id);
        let new = self.l.new_home(id);
        if let Ok(m) = std::fs::symlink_metadata(&old) {
            if m.file_type().is_symlink() {
                std::fs::remove_file(&old).map_err(|e| format!("rm {}: {e}", old.display()))?;
            } else {
                self.entry(id).root_moved = false;
                return Ok(()); // already restored
            }
        }
        if std::fs::symlink_metadata(&new).is_ok() {
            std::fs::rename(&new, &old).map_err(|e| format!("mv {} {}: {e}", new.display(), old.display()))?;
        }
        self.entry(id).root_moved = false;
        self.note(id, format!("root moved back to {}", old.display()));
        Ok(())
    }

    fn wait_ports_free(&self, spec: &ServiceSpec, timeout: Duration) -> Result<(), String> {
        let t0 = Instant::now();
        for (name, port) in spec_ports(spec) {
            while !port_free(port) {
                if t0.elapsed() > timeout {
                    return Err(format!("port {name}={port} still in use {} s after AMS stopped {}", timeout.as_secs(), spec.id));
                }
                std::thread::sleep(self.o.poll.min(Duration::from_millis(500)));
            }
        }
        Ok(())
    }

    fn apply(&mut self, spec: &ServiceSpec) -> Result<(), String> {
        let id = spec.id.as_str();
        if let Some(h) = &self.hub {
            let body = json!(spec);
            h.post("/v1/apply", &[], &body).map_err(|e| format!("hub apply: {e:?}"))?;
            self.note(id, format!("applied through the hub ({})", h.client.base.display()));
            return Ok(());
        }
        // Offline: realize the declaration here, the way the controller would (architecture §5.2).
        let label = self.label(id);
        let svc_dir = self.l.state.join("services").join(id);
        super::mkdir_mode(&self.l.state, 0o700)?;
        super::mkdir_mode(&self.l.state.join("services"), 0o700)?;
        super::mkdir_mode(&svc_dir, 0o700)?;
        let ls = crate::launch::LaunchSpec {
            version: 1,
            argv: spec.exec.argv.clone(),
            workdir: spec.exec.workdir.clone(),
            env: spec.exec.env.clone(),
            secrets: spec.exec.secrets.clone(),
            stop_timeout_s: Some(spec.launchd.stop_timeout_s),
            job: false,
        };
        write_atomic(&svc_dir.join("launch.json"), &serde_json::to_vec_pretty(&ls).unwrap_or_default(), 0o600)?;
        let logs = self.l.logs_root.join(id);
        std::fs::create_dir_all(&logs).map_err(|e| format!("{}: {e}", logs.display()))?;
        let plist = self.l.launch_agents.join(format!("{label}.plist"));
        write_atomic(&plist, launchd::service_plist(&label, &self.l.sm_bin, spec, &logs).as_bytes(), 0o644)?;
        if spec.desired == Desired::Running {
            launchd::enable(&label)?;
            if launchd::print(&label) == Job::NotLoaded {
                launchd::bootstrap(&plist)?;
            }
            self.note(id, format!("bootstrapped {label}"));
        } else {
            self.note(id, format!("wrote {} (not loaded: desired stopped)", plist.display()));
        }
        Ok(())
    }

    /// Removes the service-manager side of one service and waits until its job is gone.
    fn unapply(&mut self, spec: &ServiceSpec) -> Result<(), String> {
        let id = spec.id.as_str();
        let label = self.label(id);
        if let Some(h) = &self.hub {
            match h.delete(&format!("/v1/services/{id}")) {
                Ok(_) => {}
                Err(CtlError::Failed { status: Some(404), .. }) => {}
                Err(e) => return Err(format!("hub delete: {e:?}")),
            }
        } else {
            launchd::bootout(&label)?;
            let _ = std::fs::remove_file(self.l.launch_agents.join(format!("{label}.plist")));
            let _ = std::fs::remove_file(self.l.state.join("services").join(id).join("launch.json"));
        }
        let t0 = Instant::now();
        let limit = Duration::from_secs(spec.launchd.stop_timeout_s as u64 + 30);
        while launchd::print(&label) != Job::NotLoaded {
            if t0.elapsed() > limit {
                return Err(format!("{label} still loaded {} s after removal", limit.as_secs()));
            }
            std::thread::sleep(self.o.poll);
        }
        self.wait_ports_free(spec, Duration::from_secs(30))?;
        self.note(id, "service-manager side removed".into());
        Ok(())
    }

    /// Health gate: the job runs, then (after the start grace) 3 consecutive passing probes.
    fn gate(&mut self, spec: &ServiceSpec) -> Result<(), String> {
        let id = spec.id.as_str();
        let label = self.label(id);
        let grace = Duration::from_secs(spec.health.iter().map(|h| h.start_grace_s).max().unwrap_or(0) as u64);
        let deadline = Instant::now() + grace + self.o.gate_timeout;
        // 1. the job is loaded and has a pid (the controller bootstraps it in hub mode).
        let mut pid = None;
        while pid.is_none() {
            pid = launchd::print(&label).pid();
            if pid.is_none() {
                if Instant::now() > deadline {
                    return Err(format!("{label} not running within {} s", (grace + self.o.gate_timeout).as_secs()));
                }
                std::thread::sleep(self.o.poll);
            }
        }
        self.note(id, format!("running under launchd, pid {}", pid.unwrap_or(0)));
        // 2. three consecutive passes (same pid when there is no health check).
        let mut streak = 0;
        let mut last_err = String::new();
        loop {
            let now_pid = launchd::print(&label).pid();
            let pass = if spec.health.is_empty() {
                let same = now_pid.is_some() && now_pid == pid;
                if !same {
                    last_err = format!("pid changed {pid:?} → {now_pid:?} (crashed?)");
                    pid = now_pid;
                }
                same
            } else {
                match spec.health.iter().map(probe).find(|r| r.is_err()) {
                    None => true,
                    Some(Err(e)) => {
                        last_err = e;
                        false
                    }
                    Some(Ok(())) => true,
                }
            };
            streak = if pass { streak + 1 } else { 0 };
            if streak >= 3 {
                self.note(id, "health gate passed (3 consecutive)".into());
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("health gate failed after {} s: {last_err}", (grace + self.o.gate_timeout).as_secs()));
            }
            std::thread::sleep(self.o.poll);
        }
    }

    /// Puts one service back on AMS after a failed step. `ams_start` is false when the AMS
    /// supervisor is stopped (rollback restarts it, and it starts every service itself).
    fn return_to_ams(&mut self, id: &str, spec: &ServiceSpec, failed_at: Phase, ams_start: bool) -> Result<(), CtlError> {
        self.say(format!("  {id}: returning to AMS"));
        let r = (|| -> Result<(), String> {
            if failed_at.sm_side() {
                self.unapply(spec)?;
            }
            if self.entry(id).root_moved || std::fs::symlink_metadata(self.l.ams_root(id)).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                self.restore_root(id)?;
            }
            self.remove_created_secrets(id);
            if ams_start && spec.desired == Desired::Running {
                match self.ams(&["start", id]) {
                    Ok(_) => {}
                    Err(e) if e.contains("still running") => {}
                    Err(e) => return Err(e),
                }
                self.note(id, "ams ctl start".into());
            }
            Ok(())
        })();
        match r {
            Ok(()) => {
                self.set_phase(id, Phase::ReturnedToAms)?;
                Ok(())
            }
            Err(e) => {
                self.note(id, format!("could not return to AMS: {e}"));
                self.save()?;
                Err(CtlError::failed(
                    format!("{id}: failed, and putting it back on AMS failed too: {e}"),
                    format!("stopped here so nothing else changes. Fix by hand (journal {}), or run `cutover-from-ams --rollback`", self.jpath.display()),
                ))
            }
        }
    }

    fn remove_created_secrets(&mut self, id: &str) {
        let names = std::mem::take(&mut self.entry(id).created_secrets);
        for n in &names {
            let _ = std::fs::remove_file(self.l.state.join("secrets").join(id).join(n));
        }
        if !names.is_empty() {
            self.note(id, format!("removed copied secrets {}", names.join(",")));
        }
    }

    fn stop_supervisor(&mut self) -> Result<(), CtlError> {
        self.say("every service runs under launchd; stopping the AMS supervisor");
        super::mkdir_mode(&self.l.archive, 0o700).map_err(|e| CtlError::failed(e, ""))?;
        for label in self.o.ams_labels.clone() {
            let label = label.as_str();
            let plist = self.l.launch_agents.join(format!("{label}.plist"));
            let loaded = launchd::print(label) != Job::NotLoaded;
            if !loaded && !plist.exists() {
                continue;
            }
            if loaded {
                launchd::bootout(label).map_err(|e| CtlError::failed(e, "boot it out by hand, then run again"))?;
                let t0 = Instant::now();
                while launchd::print(label) != Job::NotLoaded {
                    if t0.elapsed() > Duration::from_secs(120) {
                        return Err(CtlError::failed(format!("{label} still loaded after 120 s"), "check `launchctl print gui/$UID/{label}`"));
                    }
                    std::thread::sleep(self.o.poll);
                }
            }
            if plist.exists() {
                let to = self.l.archive.join(format!("{label}.plist"));
                std::fs::rename(&plist, &to).map_err(|e| CtlError::failed(format!("archive {}: {e}", plist.display()), ""))?;
                self.j.supervisor.archived.push(Archived { label: label.into(), from: plist.display().to_string(), to: to.display().to_string() });
            }
            self.say(format!("  {label}: booted out, plist parked in {}", self.l.archive.display()));
            self.save()?;
        }
        let now = now_ms();
        self.j.supervisor.stopped = true;
        self.j.supervisor.stopped_at = Some(rfc3339(now));
        self.j.supervisor.delete_after = Some(rfc3339(now + RETENTION_DAYS * 86_400_000));
        self.save()
    }

    fn summary(&self) -> Result<i32, CtlError> {
        let not_done: Vec<&Entry> = self.j.services.iter().filter(|e| e.phase != Phase::Done).collect();
        if self.o.json {
            println!("{}", json!({"ok": not_done.is_empty(), "journal": self.jpath, "state": self.j}));
        } else {
            let mut t = crate::ctl::table::Table::new(&["service", "phase", "error"]);
            for e in &self.j.services {
                t.row(vec![e.id.clone(), e.phase.name().into(), e.error.clone().unwrap_or_default()]);
            }
            println!();
            t.print();
            if let Some(d) = &self.j.supervisor.delete_after {
                println!("AMS is stopped. Rollback stays possible until {d} (`cutover-from-ams --rollback`); after that delete the AMS code, plists, declarations, secrets and the tcc-host launcher, and revoke the launcher's FDA.");
            }
            let back: Vec<&str> = not_done.iter().filter(|e| e.phase == Phase::ReturnedToAms).map(|e| e.id.as_str()).collect();
            if !back.is_empty() {
                println!("back on AMS (fix, then retry with `--only {}`): {}", back.join(","), back.join(", "));
            }
            println!("journal: {}", self.jpath.display());
        }
        Ok(if not_done.is_empty() || (self.o.only.is_some() && not_done.iter().all(|e| e.phase == Phase::Pending)) { 0 } else { 1 })
    }

    // ------------------------------------------------------------------ rollback

    fn rollback(&mut self) -> Result<i32, CtlError> {
        // Specs from the journal's declarations dir (needed for timeouts and ports).
        if !self.o.decls.join("services").exists() {
            self.o.decls = PathBuf::from(&self.j.decls);
        }
        self.load_specs()?;
        let ids: Vec<String> = self.j.services.iter().map(|e| e.id.clone()).collect();
        let mut order = ordered(&ids);
        order.reverse();
        if let Some(only) = &self.o.only {
            if self.j.supervisor.stopped {
                return Err(CtlError::failed(
                    "the AMS supervisor is stopped; restarting it for a partial rollback would also start every service that stays on service-manager",
                    "roll back everything (`--rollback` without --only)",
                ));
            }
            order.retain(|i| only.contains(i));
        }
        let todo: Vec<String> = order.into_iter().filter(|i| self.j.services.iter().any(|e| &e.id == i && e.phase.in_flight())).collect();
        let restart_supervisor = self.j.supervisor.stopped;
        if self.o.dry {
            let mut lines = vec![];
            for id in &todo {
                let e = self.j.services.iter().find(|e| &e.id == id).cloned().expect("entry");
                lines.push(format!("{id} (journal: {})", e.phase.name()));
                if e.phase.sm_side() {
                    lines.push(format!("  remove the service-manager side ({})", if self.hub.is_some() { "hub DELETE /v1/services/<id>" } else { "launchctl bootout, rm plist + launch.json" }));
                }
                if e.root_moved {
                    lines.push(format!("  rm symlink {0}; mv {1} {0}", self.l.ams_root(id).display(), self.l.new_home(id).display()));
                }
                if !e.created_secrets.is_empty() {
                    lines.push(format!("  rm copied secrets {}", e.created_secrets.join(",")));
                }
                if !restart_supervisor && e.desired == "running" {
                    lines.push(format!("  ams ctl start {id}"));
                }
            }
            if restart_supervisor {
                for a in &self.j.supervisor.archived {
                    lines.push(format!("mv {} {}; launchctl enable + bootstrap {}", a.to, a.from, a.label));
                }
            } else if self.o.only.is_none() {
                for s in &self.j.early_stopped {
                    lines.push(format!("ams ctl start {s}"));
                }
            }
            if self.o.json {
                println!("{}", json!({"dry_run": true, "rollback": lines}));
            } else {
                println!("rollback plan (dry run, nothing changed):");
                for l in &lines {
                    println!("  {l}");
                }
            }
            return Ok(0);
        }
        self.j.rollback_started_at = Some(rfc3339(now_ms()));
        self.j.rollback_finished_at = None;
        self.save()?;
        for id in &todo {
            let phase = self.entry(id).phase;
            let spec = match self.specs.get(id) {
                Some(s) => s.clone(),
                None => return Err(CtlError::failed(format!("{id}: declaration missing from {}", self.o.decls.display()), "restore the imported declarations (pass --decls)")),
            };
            self.say(format!("{id}: rolling back from {}", phase.name()));
            let r = (|| -> Result<(), String> {
                if phase.sm_side() {
                    self.unapply(&spec)?;
                }
                if self.entry(id).root_moved {
                    self.restore_root(id)?;
                }
                self.remove_created_secrets(id);
                if !restart_supervisor && spec.desired == Desired::Running {
                    match self.ams(&["start", id]) {
                        Ok(_) => {}
                        Err(e) if e.contains("still running") => {}
                        Err(e) => return Err(e),
                    }
                    self.note(id, "ams ctl start".into());
                }
                Ok(())
            })();
            if let Err(e) = r {
                self.note(id, format!("rollback failed: {e}"));
                self.save()?;
                return Err(CtlError::failed(format!("{id}: rollback failed: {e}"), "fix it by hand and run `--rollback` again; finished services are skipped"));
            }
            self.set_phase(id, Phase::RolledBack)?;
        }
        if restart_supervisor {
            for a in self.j.supervisor.archived.clone() {
                if Path::new(&a.to).exists() {
                    std::fs::rename(&a.to, &a.from).map_err(|e| CtlError::failed(format!("restore {}: {e}", a.from), ""))?;
                }
                launchd::enable(&a.label).map_err(|e| CtlError::failed(e, ""))?;
                if launchd::print(&a.label) == Job::NotLoaded {
                    launchd::bootstrap(Path::new(&a.from)).map_err(|e| CtlError::failed(e, "bootstrap it by hand"))?;
                }
                self.say(format!("{}: restored and bootstrapped", a.label));
            }
            self.j.supervisor = Supervisor::default();
            self.save()?;
            self.say("AMS supervisor is back; it starts every declared service itself");
        } else if self.o.only.is_none() {
            for s in self.j.early_stopped.clone() {
                match self.ams(&["start", &s]) {
                    Ok(_) => self.say(format!("ams ctl start {s}")),
                    Err(e) => self.say(format!("warning: ams ctl start {s}: {e}")),
                }
            }
            self.j.early_stopped.clear();
        }
        if self.o.only.is_none() || self.j.services.iter().all(|e| !e.phase.in_flight()) {
            self.j.rollback_finished_at = Some(rfc3339(now_ms()));
        } else {
            self.j.rollback_started_at = None; // partial: the cutover may continue later
        }
        self.save()?;
        if self.o.json {
            println!("{}", json!({"ok": true, "journal": self.jpath, "state": self.j}));
        } else {
            println!("rollback done: {} service(s) back on AMS; journal {}", todo.len(), self.jpath.display());
        }
        Ok(0)
    }
}

/// True when nothing accepts connections on the port and it can be bound on 127.0.0.1.
pub fn port_free(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
        return false;
    }
    std::net::TcpListener::bind(addr).is_ok()
}

fn expect_ok(expect: &str, code: u16) -> bool {
    expect.split(',').any(|r| match r.trim().split_once('-') {
        Some((a, b)) => a.trim().parse::<u16>().is_ok_and(|a| code >= a) && b.trim().parse::<u16>().is_ok_and(|b| code <= b),
        None => r.trim().parse::<u16>() == Ok(code),
    })
}

/// One health probe from this machine (same semantics as the controller's checks).
pub fn probe(h: &HealthCheck) -> Result<(), String> {
    let timeout = Duration::from_secs(h.timeout_s.max(1) as u64);
    match h.kind.as_str() {
        "http" => {
            let target = h.target.as_deref().unwrap_or("");
            let mut url = crate::ctl::http::Url::parse(target)?;
            let path = if url.prefix.is_empty() { "/".to_string() } else { std::mem::take(&mut url.prefix) };
            let c = crate::ctl::http::Client::new(url, None, timeout);
            match c.call(hyper::Method::GET, &path, &[], None, None) {
                Ok(r) if expect_ok(&h.expect, r.status.as_u16()) => Ok(()),
                Ok(r) => Err(format!("{target}: HTTP {}", r.status.as_u16())),
                Err(e) => Err(format!("{target}: {e}")),
            }
        }
        "tcp" => {
            let target = h.target.as_deref().unwrap_or("");
            use std::net::ToSocketAddrs;
            let addr = target.to_socket_addrs().map_err(|e| format!("{target}: {e}"))?.next().ok_or_else(|| format!("{target}: no address"))?;
            std::net::TcpStream::connect_timeout(&addr, timeout).map(|_| ()).map_err(|e| format!("{target}: {e}"))
        }
        "command" => {
            let (prog, rest) = h.argv.split_first().ok_or("empty argv")?;
            let mut child = Command::new(prog).args(rest).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().map_err(|e| format!("{prog}: {e}"))?;
            let t0 = Instant::now();
            loop {
                if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
                    return if st.success() { Ok(()) } else { Err(format!("{prog} exited {st}")) };
                }
                if t0.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{prog} timed out"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        k => Err(format!("unknown health kind {k}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expect_ranges() {
        assert!(expect_ok("200-399", 204));
        assert!(!expect_ok("200-399", 404));
        assert!(expect_ok("200,204", 204));
    }

    #[test]
    fn port_probe() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        assert!(!port_free(p));
        drop(l);
        assert!(port_free(p));
    }
}
