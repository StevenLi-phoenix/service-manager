//! Runtime adapters. macOS: launchd (plist, launchctl, kqueue exit watcher). Linux: Docker
//! (thin Engine API client, container policy, reconcile, cgroup v2 metrics).

pub mod cgroup;
pub mod container;
pub mod dev;
pub mod docker;
#[cfg(target_os = "macos")]
pub mod launchd;
pub mod reconcile;
