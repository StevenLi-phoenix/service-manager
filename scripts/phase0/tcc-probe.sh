#!/bin/bash
# Phase 0 experiment 2 (runs on mini): does a child of `service-manager launch` inherit
# service-manager's Full Disk Access? Bootstraps a one-shot test job
# app.lishuyu.service-manager.p0test.probe whose program lists a TCC-protected path.
# Usage: tcc-probe.sh <run|down|footprint> [protected-path]
#   footprint: run a long-lived child (sleep) and print the footprint of the launch parent
set -euo pipefail
P0=/tmp/sm-p0-tcc
BIN=$HOME/srv/bin/service-manager
LABEL=app.lishuyu.service-manager.p0test.probe
DOMAIN=gui/$(id -u)
TARGET=${2:-/Volumes/MiniSSD}
ACTION=${1:-run}
case $ACTION in
  down) launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true; exit 0 ;;
esac
install -d -m 700 "$P0/state" "$P0/state/services" "$P0/state/services/probe"
mkdir -p "$P0/logs"
cat > "$P0/state/services/probe/launch.json" <<J
{"version":1,"argv":["/bin/sh","-c","$( [ "$ACTION" = footprint ] && echo 'sleep 30; ' )if /bin/ls '$TARGET' >/dev/null 2>\$TMPERR; then echo \"\$(date -u +%FT%TZ) RESULT=allowed\"; else echo \"\$(date -u +%FT%TZ) RESULT=denied: \$(cat \$TMPERR)\"; fi; ps -o pid,ppid,pgid,command -p \$\$,\$PPID"],"env":{"PATH":"/usr/bin:/bin","TMPERR":"$P0/ls.err"},"stop_timeout_s":5}
J
chmod 600 "$P0/state/services/probe/launch.json"
cat > "$P0/$LABEL.plist" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>$BIN</string><string>launch</string><string>probe</string></array>
  <key>EnvironmentVariables</key><dict><key>SERVICE_MANAGER_STATE_DIR</key><string>$P0/state</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><false/>
  <key>ExitTimeOut</key><integer>5</integer>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardOutPath</key><string>$P0/logs/probe.out</string>
  <key>StandardErrorPath</key><string>$P0/logs/probe.err</string>
</dict></plist>
PL
plutil -lint -s "$P0/$LABEL.plist"
launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
launchctl enable "$DOMAIN/$LABEL"
launchctl bootstrap "$DOMAIN" "$P0/$LABEL.plist"
sleep 2
if [ "$ACTION" = footprint ]; then
  pid=$(launchctl print "$DOMAIN/$LABEL" | awk '/^\tpid = /{print $3; exit}')
  child=$(pgrep -P "$pid" | head -1)
  echo "launch pid=$pid child=$child"
  "$BIN" dev footprint "$pid" "$child"
  ps -o pid,rss,vsz,command -p "$pid","$child"
fi
tail -4 "$P0/logs/probe.out"
tail -2 "$P0/logs/probe.err"
launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
