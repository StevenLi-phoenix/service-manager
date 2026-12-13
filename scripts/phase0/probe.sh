#!/bin/sh
# Test service for the launchd experiment. Logs lifecycle and signals to $EVENTS,
# prints a numbered line to stdout every 0.2 s (for the log-truncation test).
# Modes: run | ignore-term | exit0 | exit1 | crash
mode=${1:-run}
ts() { /usr/bin/perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
ev() { echo "$(ts) pid=$$ $*" >> "$EVENTS"; }
ev "start mode=$mode ppid=$PPID pgid=$(ps -o pgid= -p $$ | tr -d ' ')"
trap 'ev "got TERM"; [ "$mode" = ignore-term ] || exit 0' TERM
trap 'ev "got INT"; exit 0' INT
trap 'ev "got HUP"' HUP
case $mode in
  exit0) sleep 1; ev "exit 0"; exit 0 ;;
  exit1) sleep 1; ev "exit 1"; exit 1 ;;
  crash) sleep 1; ev "crash SEGV"; kill -SEGV $$ ;;
esac
i=0
while :; do
  i=$((i + 1))
  echo "line $i $(ts)"
  sleep 0.2
done
