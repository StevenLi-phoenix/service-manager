#!/usr/bin/env bash
# Phase 0 experiment 4 (Docker, CI-runner half). Runs on a throwaway Linux host with Docker
# (GitHub Actions ubuntu-latest): creates labeled test containers, restarts dockerd.
# Usage: scripts/phase0/docker-exp.sh <service-manager binary> <output dir>
set -euo pipefail

SM=$(realpath "$1")
OUT=$2
mkdir -p "$OUT"
L=service-manager.service
log() { echo "[$(date -u +%H:%M:%S)] $*" >&2; }
dsm() { "$SM" dev docker "$@"; }

log "ping"
dsm ping | tee "$OUT/ping.json"
docker pull -q busybox:latest >/dev/null
docker info --format '{{json .}}' | jq '{ServerVersion, CgroupDriver, CgroupVersion, KernelVersion}' | tee "$OUT/docker-info.json"

# --- a. 256-event buffer -------------------------------------------------------------------
log "a: generating events with 110 short-lived containers"
start=$(date +%s)
sleep 1
N=110
for i in $(seq 1 $N); do docker run --rm --label $L=p0 busybox true; done
sleep 1
until=$(date +%s)
dsm events --since "$start" --until "$until" | tee "$OUT/a-events.json"
# Cross-check with the docker CLI (same API underneath).
cli=$(docker events --since "$start" --until "$until" --filter type=container | wc -l)
# A window covering only the first ~5 s: if the buffer is a ring, these early events are gone.
dsm events --since "$start" --until "$((start + 5))" > "$OUT/a-events-early.json"
jq -n --argjson n $N --argjson cli "$cli" --slurpfile all "$OUT/a-events.json" --slurpfile early "$OUT/a-events-early.json" \
  '{containers: $n, returned: $all[0].count, docker_cli_lines: $cli, by_action: $all[0].by_action,
    expected_min: ($n * 4), early_window_count: $early[0].count}' | tee "$OUT/a-summary.json"

# --- b1. reconcile after a simulated gap ---------------------------------------------------
log "b1: crash loop + health container, watch with a 15 s stream gap"
docker run -d --name crash --label $L=crash --restart always busybox sh -c 'sleep 2; exit 3' >/dev/null
docker run -d --name hc --label $L=hc --health-cmd 'test -f /tmp/ok' --health-interval 2s --health-start-period 1s \
  busybox sh -c 'sleep 20; touch /tmp/ok; sleep 3600' >/dev/null
"$SM" dev docker watch --seconds 45 --disconnect-at 10 --reconnect-at 25 > "$OUT/b1-watch.jsonl" 2> "$OUT/b1-watch.log" &
wpid=$!
sleep 10.3
rc_disc=$(docker inspect -f '{{.RestartCount}}' crash)
sleep 14.4
rc_reconn=$(docker inspect -f '{{.RestartCount}}' crash)
wait $wpid
jq -s --argjson a "$rc_disc" --argjson b "$rc_reconn" '
  {restart_count_at_disconnect: $a, restart_count_before_reconnect: $b, gap_delta_expected: ($b - $a),
   reconnect_reconcile: [ .[] | select(.reason? == "reconnect") | {kind, name, delta, code} ],
   stream_events: ([ .[] | select(.via? == "stream") ] | length),
   periodic_reconcile_events: ([ .[] | select(.reason? == "periodic") ] | length),
   health_changes: [ .[] | select(.kind? == "health.changed") | {name, from, to, via} ],
   duplicate_transitions: ([ .[] | select(.kind?) | [.container, .kind, (.started_at // .finished_at // .restart_count // .to // "")] ]
                           | group_by(.) | map(select(length > 1)) | length),
   summary: (.[] | select(.summary? == true))}' "$OUT/b1-watch.jsonl" | tee "$OUT/b1-summary.json"

# --- b2. real dockerd restart --------------------------------------------------------------
log "b2: watch across systemctl restart docker"
"$SM" dev docker watch --seconds 60 > "$OUT/b2-watch.jsonl" 2> "$OUT/b2-watch.log" &
wpid=$!
sleep 10
t_restart=$(date +%s.%N)
sudo systemctl restart docker
t_back=$(date +%s.%N)
wait $wpid
jq -s --arg tr "$t_restart" --arg tb "$t_back" '
  {systemctl_restart_s: (($tb|tonumber) - ($tr|tonumber)),
   reconnect_reconcile: [ .[] | select(.reason? == "reconnect") | {kind, name, delta, code, status} ],
   markers: [ .[] | select(.marker?) ],
   summary: (.[] | select(.summary? == true))}' "$OUT/b2-watch.jsonl" | tee "$OUT/b2-summary.json"
log "b2 watch stderr:"; cat "$OUT/b2-watch.log" >&2

# --- c. cgroup numbers vs docker stats -----------------------------------------------------
log "c: cgroup reading"
docker rm -f crash hc >/dev/null
docker run -d --name busy --label $L=busy --cpus 0.5 busybox sh -c 'while :; do :; done' >/dev/null
docker run -d --name mem --label $L=mem --shm-size 256m busybox \
  sh -c 'dd if=/dev/zero of=/dev/shm/fill bs=1M count=150 2>/dev/null; sleep 3600' >/dev/null
sleep 5
: > "$OUT/c-stats.jsonl"
for round in 1 2 3; do
  for c in busy mem; do
    ours=$(dsm stats "$c" --interval-ms 1000)
    theirs=$(docker stats --no-stream --format '{{json .}}' "$c")
    jq -cn --argjson o "$ours" --argjson t "$theirs" --argjson r $round \
      '{round: $r, container: $o.container, ours_cpu_pct: $o.cpu_percent, docker_cpu: $t.CPUPerc,
        ours_mem_mib: $o.memory_used_mib, ours_mem_current_mib: $o.memory_current_mib, docker_mem: $t.MemUsage,
        cgroup: $o.sample.cgroup, net_rx: $o.sample.net_rx_bytes, net_error: $o.sample.net_error,
        io_wbytes: $o.sample.io_wbytes, oom_kill: $o.sample.oom_kill, pids: $o.sample.pids_current}' | tee -a "$OUT/c-stats.jsonl"
  done
done
echo "running as uid $(id -u) ($(id -un)), groups: $(id -Gn)" | tee "$OUT/c-user.txt"
docker rm -f busy mem >/dev/null

# --- d. footprint (from the watch summaries) -----------------------------------------------
jq -s '{b1: (.[0].summary | {rss_bytes_end, rss_bytes_max, cpu_us, cpu_share, seconds}),
        b2: (.[1].summary | {rss_bytes_end, rss_bytes_max, cpu_us, cpu_share, seconds})}' \
  "$OUT/b1-summary.json" "$OUT/b2-summary.json" | tee "$OUT/d-footprint.json"
log "done"
