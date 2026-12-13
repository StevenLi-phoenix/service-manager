# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project will use [Semantic Versioning](https://semver.org/) once it ships code.

## [Unreleased]

### Added

- 2026-12-12 — Read-only survey of the NY OpenWrt router that hosts the hub (`docs/survey/openwrt.md`).

### Changed

- 2026-12-12 — Full name `service-manager` everywhere; no `sm` abbreviation for the binary, paths, labels or event types.
- 2026-12-12 — ams (the existing signed launcher) stays the only TCC/FDA host; services launch through it via `service-manager launch`, so nothing needs to be re-granted.
- 2026-12-12 — Hub moves to the NY OpenWrt router with its data on the USB disk; phm's agent watches the hub from another failure domain.
- 2026-12-12 — Migration is one cutover from AMS with a parity checklist, a rehearsal and a 14-day rollback; the phases are regrouped around it.

- 2026-12-12 — Architecture assessment of AMS and the three hosts (`docs/assessment.md`).
- 2026-12-12 — Target architecture for `sm agent` / `sm hub` / `sm exec` (`docs/architecture.md`).
- 2026-12-12 — Migration strategy, phased plan with acceptance criteria, benchmark methods and open decisions (`docs/plan.md`).
- 2026-12-12 — Read-only host surveys (`docs/survey/`) and platform research with sources (`docs/research/`).
