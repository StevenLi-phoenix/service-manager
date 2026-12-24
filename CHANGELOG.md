# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); entry times are America/New_York (hh:mm). The project will use [Semantic Versioning](https://semver.org/) once it ships code.

## [Unreleased]

### Fixed

- 2026-12-24 17:45 — hub: `health-failed` and `source-unavailable` alerts are kept per check and per source (`data.source`). Before, all checks of a service, all http/tcp/command checks of a node and all sources of one kind on a node shared one alert: a second failure sent nothing, and the first recovery resolved the alert while the other was still down. Alerts of these two rules open during the upgrade are resolved (`rule_changed`) and fire again from the restarted controllers if still failing.
- 2026-12-24 10:20 — tests: `deferred_body_is_not_built_before_connect` uses a closed loopback port; 192.0.2.1 is reachable behind a transparent proxy.
- 2026-12-21 18:20 — controller (log source): a level the line states itself (`<timestamp> LEVEL ...`, or JSON `level`/`severity`) now decides the event in every `logs.format`; before, `plain` (the default) and `json` ignored it and graded by keyword, so factorio-bridge INFO lines with "Error" in the payload each became a `log.error` pushed to DSH (127 on 2026-12-21). Lines without a level (tracebacks, bare prints) are still graded by keyword. Timestamps with a numeric UTC offset are recognised too.
- 2026-12-17 09:15 — controller (launchd): an apply that fails while converging (`stop.pre` refuses, `bootout`/`bootstrap` errors) puts the previous plist and launch.json back, so applying the same declaration again retries instead of reporting "unchanged".
- 2026-12-17 08:40 — hub: `GET /v1/commands/{id}` returns a `logs` or `processes` command's result only to tokens with that scope (a `read` token could read it before).
- 2026-12-17 08:30 — hub: `/v1/metrics/query` rejects a `step` above ten years with 400; a huge step overflowed the bucket width and aborted the hub.
- 2026-12-15 10:05 — hub: the `data-stale` absence rule no longer counts node-offline time; the absence clock restarts while a node is offline, so a node returning from a long offline period gets the full 90 s for its first frame instead of firing `data-stale` immediately on the frame from before it left (laptop at 14:43:52Z, 30 s after node.online and resolved 0.5 s later by its first frame).

### Added

- 2026-12-24 10:20 — Scheduled jobs: `[schedule]` in a launchd declaration (`calendar` or `every_s`, optional `max_age_s`) runs the service at those times instead of keeping it alive. `launch` records each run in `last_run.json`; the controller reports `job.succeeded` / `job.failed` / `job.overdue` / `job.disabled`, shows `scheduled` with the last result as health, and `start` runs a job now. Default rule `job-failed` sends failures and overdue jobs to DSH. Upgrade the hub first, then the node that runs jobs; declarations without a schedule are unchanged on the wire.
- 2026-12-14 16:40 — Service `factorio` on mini: Factorio 2.1.25 dedicated server (Mac arm64 build, notarized Wube Developer ID, no TCC grants needed) with declaration `deploy/decls/factorio.toml` and launcher `factorio-run.sh` (installed at `~/srv/opt/factorio/`; data in `~/srv/var/factorio`, UDP 34197, RCON 127.0.0.1:27015 as TCP health check).

### Changed

- 2026-12-13 02:52 — Hub address is the Tailscale Service `http://service-manager-hub.tailc2559b.ts.net` (openwrt serves :80 → 127.0.0.1:8790); controllers, CLI, warn senders, DSH and quota-reader moved off the pinned IP, installer defaults follow.
- 2026-12-13 01:30 — Renamed the node component agent → controller everywhere: `service-manager controller [install]`, `src/controller/`, hub paths `/v1/controller/{hello,push,commands,results}`, `controller_version`, `controller.*` metrics, `<state>/controller.toml`, LaunchAgent `app.lishuyu.service-manager.controller`, units `service-manager-controller`; no compatibility aliases (hub and controllers upgrade together), installers and `controller install` remove the old agent unit/init/LaunchAgent.
- 2026-12-13 01:20 — warn: mini, phm and racknerd send to the hub's `/escalate` (per-host `ingest:warn` tokens) instead of the retired AMS intake; n8 and laptop follow when they are online.

- 2026-12-13 01:12 — Repository: service-manager's history now continues agent-managed-services (grafted after a commit that retires the Python AMS tree; last AMS state is tag `ams-final`, branch `ams-legacy`). The repository was then renamed from agent-managed-services to service-manager (GitHub redirects the old name); the earlier separate service-manager repository was deleted.
- 2026-12-13 00:35 — Cutover: mini's 11 services moved from AMS to service-manager (`cutover-from-ams`), AMS stopped with a 14-day rollback window; DSH operates services through the CLI and receives alerts from the hub (sinks dsh, notify, log).
- 2026-12-13 00:24 — openwrt: hub and agent data on the eMMC data partition `/mnt/mmcblk2p4/service-manager/`, not the USB disk; `hub --keep` sets retention per tier.

- 2026-12-13 01:05 — CI: the macOS test and the apple-darwin builds (10x billed minutes) run only for v* tags and manual runs; pushes and PRs run the Linux jobs.

### Added

- 2026-12-13 02:24 — laptop node: controller in the WSL `Ubuntu` distro (systemd, `install-linux.sh --node laptop`) managing Docker Desktop through its WSL integration socket; deploy/README documents the WSL setup.
- 2026-12-13 00:10 — `service-manager agent`: hello/push loop with a 64 MiB disk spool (frames dropped before events, `data.gap`, monotonic batch numbers, replay flag), immediate push for warning+ events, `need_schema` resend, spec resync via `/v1/specs`, protocol-mismatch backoff.
- 2026-12-13 00:10 — agent launchd runtime: per-service plist and `launch.json`/secrets, enable+bootstrap / disable+bootout / kill SIGTERM, kqueue exit watch with a 60 s `launchctl list` reconcile, crash-loop and orphan-kill events, copytruncate log rotation, per-service process-tree metrics.
- 2026-12-13 00:10 — agent Docker runtime: digest-pinned containers under node policy with deploy and rollback, adoption of existing containers by name, event stream plus inspect reconcile, cgroup metrics, demultiplexed logs.
- 2026-12-13 00:10 — agent commands: apply/remove/start/stop/restart (with `stop.pre`), logs tail/grep/since, top-N processes, secret set/check (names only), log rotation; `service-manager agent install` writes the config, token and the agent's LaunchAgent.
- 2026-12-12 23:53 — `service-manager hub`: agent protocol (hello, push with frame/event dedup and `need_schema`, command long-poll, results), event store with long-poll, SSE resume and 410 past retention, node online/offline/clock-skew/reboot events, group-committed frames with late-frame rollup rebuild.
- 2026-12-12 23:53 — hub query and operate API: state, nodes, services, sources, specs, metrics query/catalog, alerts, silences, acks; start/stop/restart, logs, processes, apply (with dry-run diff), delete, secrets (never stored), external ingest and AMS-compatible `/escalate`, all writes honouring `Idempotency-Key`.
- 2026-12-12 23:53 — `service-manager hub token create|list|revoke` with scoped bearer tokens stored as SHA-256; hourly retention (events 30 d / 200 000 rows, frames 7 d / 90 d / 2 y).
- 2026-12-12 23:06 — Rust crate and CI: tests on macOS and Linux, four release targets with a 6 MiB budget check and `SHA256SUMS`.
- 2026-12-12 23:06 — `service-manager launch <id>`: clean environment and secrets from 0600 files, child spawned in the same process group, signals forwarded, the child's exit status or signal re-raised.
- 2026-12-12 23:06 — `launch` enforces the stop timeout on the whole process group and kills a previous run's leftovers before starting; launchd SIGKILLs only the main process.
- 2026-12-12 23:06 — Node collectors for macOS (Mach, sysctl, routing socket, IOKit) and Linux/OpenWrt (procfs, sysfs), with counter-to-rate reset detection, NaN for missing values and a capability list.
- 2026-12-12 23:06 — Hub frame store in SQLite with 5 min / 1 h rollups and retention, plus `dev sim-storage` for the capacity experiment.
- 2026-12-12 23:20 — Docker thin client (API version negotiation, events stream), reconciler that reports missed transitions once, and cgroup v2 reader; `dev docker` commands and an on-demand CI experiment.
- 2026-12-12 23:20 — Phase 0 evidence: build sizes and signing, collector cost on five hosts, Docker on the CI runner and dockerd's footprint on the N1, TCC baseline and `launch` footprint on mini.
- 2026-12-12 23:06 — Phase 0 evidence: launchd semantics (`docs/evidence/phase0-launchd.md`).
- 2026-12-12 21:53 — Architecture assessment of AMS and the hosts (`docs/assessment.md`).
- 2026-12-12 21:53 — Target architecture for `service-manager agent` / `hub` / `launch`, with ams as the TCC/FDA host (`docs/architecture.md`).
- 2026-12-12 21:53 — Cutover plan from AMS: parity checklist, rehearsal, rollback, phases with acceptance criteria, benchmark methods, open decisions (`docs/plan.md`).
- 2026-12-12 21:53 — Read-only host surveys of mini, server, phm and the NY OpenWrt router (`docs/survey/`) and platform research with sources (`docs/research/`).

- 2026-12-12 23:18 — Phase 0 evidence: on mini, children of `service-manager launch` (including an ad-hoc-signed venv Python) inherit service-manager's Full Disk Access, and the grant survives an atomic upgrade to a new same-identity build.

### Fixed

- 2026-12-13 00:34 — Alerts resolve (`alert.resolved`, `reason: rule_changed`) and pending conditions clear when a rule is removed, its selector changes or its matchers stop covering the series, on hub start and on fresh frames.
- 2026-12-12 23:53 — Frame columns without labels deserialize again (`Series.labels` defaults to empty).
- 2026-12-12 23:20 — Stopping a container no longer reports a false `healthy→unhealthy` health change.
- 2026-12-12 23:20 — macOS interface metrics read names and IPv4 presence from one routing-socket dump (7.5 ms → under 1 ms per sample on mini).

### Changed

- 2026-12-12 23:21 — After the cutover AMS stays stopped; its code, declarations, launcher and FDA grant are kept for 14 days only for rollback, then deleted and revoked.
- 2026-12-12 22:31 — service-manager itself is the signed TCC/FDA host: granted once at `~/srv/bin/service-manager`, services inherit as children of `service-manager launch`; tcc-host retires after the cutover.
- 2026-12-12 22:31 — Everything is managed by service-manager ("k8s, not so fancy"): mini at the cutover, server's DSH compose project and openwrt's services in Phase 2; phm undecided.
- 2026-12-12 22:31 — No auto-repair: unhealthy services only raise events; DSH does repairs later through the CLI. service-ops retires and DSH switches to the CLI.
- 2026-12-12 22:31 — Agents use only the CLI (`--json`); no MCP.
- 2026-12-12 22:16 — Full name `service-manager` everywhere; no `sm` abbreviation for the binary, paths, labels or event types.
- 2026-12-12 22:16 — Hub moves from server to the NY OpenWrt router with its data on the USB disk; phm's agent watches the hub from another failure domain.
- 2026-12-12 22:16 — Migration is one cutover from AMS instead of a gradual strangler; phases are regrouped around it.
