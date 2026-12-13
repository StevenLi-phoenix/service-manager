#!/usr/bin/env bash
# Install or upgrade the service-manager agent on a systemd host (server, phm). Run as root.
#
#   deploy/install-linux.sh --from <file|http(s) URL> [--sha256 HEX] --node <server|phm> [--hub URL]
#
# 1. Fetches the binary into a temp file in /usr/local/bin, checks the SHA-256 (optional) and that
#    it runs on this machine, then renames it over /usr/local/bin/service-manager (atomic).
# 2. Installs the unit, writes /etc/default/service-manager-agent if absent, enables and
#    (re)starts service-manager-agent. State: /var/lib/service-manager (0700).
set -euo pipefail

DEST_DIR=/usr/local/bin
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"
UNIT=/etc/systemd/system/service-manager-agent.service
ENVF=/etc/default/service-manager-agent

from="" sha="" node="" hub="http://100.114.202.12:8790"
while [ $# -gt 0 ]; do
	case "$1" in
	--from) from="$2"; shift 2 ;;
	--sha256) sha="$2"; shift 2 ;;
	--node) node="$2"; shift 2 ;;
	--hub) hub="$2"; shift 2 ;;
	-h | --help) sed -n '2,10p' "$0"; exit 0 ;;
	*) echo "install-linux: unknown argument $1" >&2; exit 2 ;;
	esac
done
[ -n "$from" ] || { echo "install-linux: --from <file|URL> is required" >&2; exit 2; }
[ -n "$node" ] || { echo "install-linux: --node <name> is required" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "install-linux: run as root" >&2; exit 2; }
command -v systemctl >/dev/null || { echo "install-linux: no systemd here; on OpenWrt use install-openwrt.sh" >&2; exit 2; }

log() { printf 'install-linux: %s\n' "$*"; }

tmp="$(mktemp "$DEST_DIR/.service-manager.new.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
case "$from" in
http://* | https://*) log "downloading $from"; curl -fsSL --retry 3 -o "$tmp" "$from" ;;
*) log "copying $from"; cp "$from" "$tmp" ;;
esac
chmod 755 "$tmp"
if [ -n "$sha" ]; then
	got="$(sha256sum "$tmp" | awk '{print $1}')"
	[ "$got" = "$sha" ] || { echo "install-linux: SHA-256 mismatch: got $got, want $sha" >&2; exit 1; }
	log "sha256 ok"
fi
"$tmp" version --json >/dev/null || { echo "install-linux: the new binary does not run here (wrong target?)" >&2; exit 1; }
mv -f "$tmp" "$DEST"
trap - EXIT
log "installed $("$DEST" version) at $DEST"

install -m 0644 "$HERE/systemd/service-manager-agent.service" "$UNIT"
if [ ! -f "$ENVF" ]; then
	umask 022
	printf 'SERVICE_MANAGER_LOG=info\n' >"$ENVF"
	log "wrote $ENVF"
fi
# agent.toml (node, hub) and the node token (stdin; empty stdin keeps an existing token).
STATE=/var/lib/service-manager
install -d -m 0700 "$STATE"
if [ -t 0 ]; then
	"$DEST" agent install --hub "$hub" --node "$node" --state "$STATE" --no-load </dev/null
else
	"$DEST" agent install --hub "$hub" --node "$node" --state "$STATE" --no-load
fi
[ -s "$STATE/token" ] || { echo "install-linux: no token in $STATE/token; pipe a node:$node token into this script" >&2; exit 1; }
systemctl daemon-reload
systemctl enable service-manager-agent.service >/dev/null
systemctl restart service-manager-agent.service
sleep 1
systemctl is-active --quiet service-manager-agent.service || {
	echo "install-linux: service-manager-agent is not active; journalctl -u service-manager-agent -n 50" >&2
	exit 1
}
log "service-manager-agent active; check with: $DEST doctor"
