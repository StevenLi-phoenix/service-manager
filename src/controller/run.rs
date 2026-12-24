//! The controller process: one current-thread tokio runtime with a `LocalSet`; tasks for the
//! pusher, the collector, the command poller, runtime observers and sources.

use std::rc::Rc;
use std::time::Duration;

use super::config::Config;
use super::core::Core;
use super::fsutil::mkdir_private;
use super::hubclient::HubClient;
use super::sources::Sources;
use super::spool::Spool;
use crate::collect::Capability;
use crate::log;
use crate::util::{ERROR, INFO};

pub fn run(cfg: Config, token: String) -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            log!(ERROR, "controller", "tokio runtime: {e}");
            return 71;
        }
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, run_async(cfg, token))
}

fn cap(metric: &str, ok: bool, reason: Option<String>) -> Capability {
    Capability { metric: metric.into(), available: ok, reason: if ok { None } else { reason } }
}

async fn run_async(cfg: Config, token: String) -> i32 {
    for d in [cfg.state_dir.clone(), cfg.state_dir.join("services"), cfg.state_dir.join("secrets")] {
        if let Err(e) = mkdir_private(&d) {
            log!(ERROR, "controller", "{}: {e}", d.display());
            return 73;
        }
    }
    let hub = match HubClient::new(&cfg.hub, token) {
        Ok(h) => h,
        Err(e) => {
            log!(ERROR, "controller", "{e}");
            return 78;
        }
    };
    let spool = match Spool::open(&cfg.spool_dir(), cfg.spool_max_bytes) {
        Ok(s) => s,
        Err(e) => {
            log!(ERROR, "controller", "spool {}: {e}", cfg.spool_dir().display());
            return 73;
        }
    };
    log!(INFO, "controller", "starting: node {}, hub {}, state {}, interval {} s, pid {}", cfg.node, cfg.hub, cfg.state_dir.display(), cfg.collect_interval_s, std::process::id());
    let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (fr_tx, fr_rx) = tokio::sync::mpsc::unbounded_channel();
    let sources = Sources::new(&cfg.node, ev_tx.clone()).with_open_failures(cfg.state_dir.join("open_failures.json"));
    #[cfg(target_os = "macos")]
    let (ex_tx, mut ex_rx) = tokio::sync::mpsc::unbounded_channel();
    #[cfg(target_os = "macos")]
    let watcher = match crate::runtime::launchd::ExitWatcher::start(ex_tx) {
        Ok(w) => w,
        Err(e) => {
            log!(ERROR, "controller", "kqueue: {e}");
            return 71;
        }
    };
    let core = Rc::new(Core::new(
        cfg,
        sources,
        ev_tx,
        #[cfg(target_os = "macos")]
        watcher,
    ));

    // Cached declarations: the controller manages services with the hub down.
    let ids = core.load_cache();
    log!(INFO, "controller", "cached declarations: {}", if ids.is_empty() { "none".to_string() } else { ids.join(", ") });
    for id in &ids {
        if let Some(spec) = core.spec_of(id) {
            core.sources.borrow_mut().apply_service(&spec, core.log_input(&spec));
        }
    }
    if let Some((n, _)) = core.node_spec.borrow().clone() {
        core.sources.borrow_mut().apply_node(&n);
    }

    let mut extra = vec![];
    #[cfg(target_os = "macos")]
    {
        extra.push(cap("tcc.fda", core.fda == Some(true), Some(match core.fda {
            Some(false) => "Full Disk Access not granted to this binary".into(),
            _ => "could not probe ~/Library/Safari".into(),
        })));
        let gui = core.lc.gui_session().await;
        extra.push(cap("launchd.gui_session", gui, Some(format!("{} does not exist (no GUI login session)", core.lc.domain()))));
        extra.push(cap("runtime.launchd", true, None));
        super::rt_launchd::startup(&core).await;
    }
    let sock = core.cfg.docker_socket();
    extra.push(cap("runtime.docker", sock.exists(), Some(format!("{} not found", sock.display()))));

    let shutdown = Rc::new(tokio::sync::Notify::new());
    let pusher = super::push::Pusher::new(core.clone(), hub.clone(), spool);
    let push_task = tokio::task::spawn_local(pusher.run(fr_rx, ev_rx, shutdown.clone()));
    tokio::task::spawn_local(super::push::collect_loop(core.clone(), fr_tx, extra));
    tokio::task::spawn_local(super::commands::poll_loop(core.clone(), hub));
    tokio::task::spawn_local(super::rt_docker::observe_loop(core.clone()));
    #[cfg(target_os = "macos")]
    {
        let c = core.clone();
        tokio::task::spawn_local(async move {
            while let Some(st) = ex_rx.recv().await {
                super::rt_launchd::on_exit(&c, st);
            }
        });
        let c = core.clone();
        tokio::task::spawn_local(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(60));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv.tick().await;
            loop {
                iv.tick().await;
                super::rt_launchd::reconcile(&c).await;
                c.age_crashes();
                super::rt_launchd::rotate(&c, None, false).await;
            }
        });
    }

    wait_for_signal().await;
    log!(INFO, "controller", "stopping: flushing the push queue (services keep running)");
    shutdown.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), push_task).await;
    0
}

async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => log!(INFO, "controller", "SIGTERM"),
        _ = int.recv() => log!(INFO, "controller", "SIGINT"),
    }
}
