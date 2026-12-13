#!/bin/bash
# Helpers for Phase 0 experiment 1 (launchd semantics). Source it, then call:
#   p0_setup <id> <probe-mode> <keepalive: true|false|onfailure> <exit_timeout_s> [throttle_s]
#   p0_pid <id> | p0_print <id> | p0_down <id> | p0_events
# Everything lives under $P0 (default /tmp/sm-p0-launchd); labels are
# app.lishuyu.service-manager.p0test.<id>. Nothing is written to ~/Library/LaunchAgents.
set -euo pipefail
P0=${P0:-/tmp/sm-p0-launchd}
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
DOMAIN=gui/$(id -u)
export EVENTS=$P0/events.log

p0_label() { echo "app.lishuyu.service-manager.p0test.$1"; }

p0_init() {
  mkdir -p "$P0/bin" "$P0/logs"
  install -d -m 700 "$P0/state" "$P0/state/services"
  install -m 755 "${SM_BIN:-$REPO/target/release/service-manager}" "$P0/bin/service-manager"
  install -m 755 "$REPO/scripts/phase0/probe.sh" "$P0/bin/probe.sh"
  : > "$EVENTS"
}

p0_setup() {
  local id=$1 mode=$2 ka=$3 eto=$4 thr=${5:-2} label ka_xml
  label=$(p0_label "$id")
  install -d -m 700 "$P0/state/services/$id"
  printf '{"version":1,"argv":["%s","%s"],"env":{"EVENTS":"%s","PATH":"/usr/bin:/bin"},"stop_timeout_s":%s}' \
    "$P0/bin/probe.sh" "$mode" "$EVENTS" "$eto" > "$P0/state/services/$id/launch.json"
  chmod 600 "$P0/state/services/$id/launch.json"
  case $ka in
    true) ka_xml='<true/>' ;;
    false) ka_xml='<false/>' ;;
    onfailure) ka_xml='<dict><key>SuccessfulExit</key><false/><key>Crashed</key><true/></dict>' ;;
  esac
  mkdir -p "$P0/logs/$id"
  cat > "$P0/$label.plist" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$P0/bin/service-manager</string><string>launch</string><string>$id</string></array>
  <key>EnvironmentVariables</key><dict><key>SERVICE_MANAGER_STATE_DIR</key><string>$P0/state</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>$ka_xml
  <key>ThrottleInterval</key><integer>$thr</integer>
  <key>ExitTimeOut</key><integer>$eto</integer>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardOutPath</key><string>$P0/logs/$id/stdout.log</string>
  <key>StandardErrorPath</key><string>$P0/logs/$id/stderr.log</string>
</dict></plist>
PL
  plutil -lint -s "$P0/$label.plist"
  launchctl enable "$DOMAIN/$label"
  launchctl bootstrap "$DOMAIN" "$P0/$label.plist"
}

p0_print() { launchctl print "$DOMAIN/$(p0_label "$1")"; }
p0_pid() { p0_print "$1" 2>/dev/null | awk '/^\tpid = /{print $3; exit}'; }
p0_field() { p0_print "$1" 2>/dev/null | awk -v k="$2" -F' = ' '$1 ~ "^\t"k"$" {print $2; exit}'; }
p0_down() { launchctl bootout "$DOMAIN/$(p0_label "$1")" 2>/dev/null || true; }
p0_events() { cat "$EVENTS"; }
p0_now() { /usr/bin/perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
p0_children() { pgrep -P "$1" || true; }
