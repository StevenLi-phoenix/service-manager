#!/usr/bin/env bash
# Install or upgrade the service-manager controller on a systemd host (server, phm, laptop WSL). Run as root.
#
#   deploy/install-linux.sh --from <file|http(s) URL> [--sha256 HEX] --node <server|phm|laptop> [--hub URL]
#
# 1. Fetches the binary into a temp file in /usr/local/bin, checks the SHA-256 (optional) and that
#    it runs on this machine, then renames it over /usr/local/bin/service-manager (atomic).
# 2. Installs the unit, writes /etc/default/service-manager-controller if absent, enables and
#    (re)starts service-manager-controller. State: /var/lib/service-manager (0700).
set -euo pipefail

DEST_DIR=/usr/local/bin
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"
UNIT=/etc/systemd/system/service-manager-controller.service
ENVF=/etc/default/service-manager-controller

from="" sha="" node="" hub="http://service-manager-hub.tailc2559b.ts.net"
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

# Migration from the pre-rename agent: stop and remove exactly service-manager-agent.service.
OLD_UNIT=/etc/systemd/system/service-manager-agent.service
OLD_ENVF=/etc/default/service-manager-agent
if [ -f "$OLD_UNIT" ]; then
	systemctl disable --now service-manager-agent.service >/dev/null 2>&1 || true
	rm -f "$OLD_UNIT"
	log "stopped, disabled and removed $OLD_UNIT"
fi
if [ -f "$OLD_ENVF" ]; then
	if [ -f "$ENVF" ]; then rm -f "$OLD_ENVF"; else mv "$OLD_ENVF" "$ENVF"; fi
	log "migrated $OLD_ENVF"
fi
if [ -f /var/lib/service-manager/agent.toml ] && [ ! -f /var/lib/service-manager/controller.toml ]; then
	mv /var/lib/service-manager/agent.toml /var/lib/service-manager/controller.toml
	log "moved agent.toml to controller.toml"
fi
install -m 0644 "$HERE/systemd/service-manager-controller.service" "$UNIT"
if [ ! -f "$ENVF" ]; then
	umask 022
	printf 'SERVICE_MANAGER_LOG=info\n' >"$ENVF"
	log "wrote $ENVF"
fi
# controller.toml (node, hub) and the node token (stdin; empty stdin keeps an existing token).
STATE=/var/lib/service-manager
install -d -m 0700 "$STATE"
if [ -t 0 ]; then
	"$DEST" controller install --hub "$hub" --node "$node" --state "$STATE" --no-load </dev/null
else
	"$DEST" controller install --hub "$hub" --node "$node" --state "$STATE" --no-load
fi
[ -s "$STATE/token" ] || { echo "install-linux: no token in $STATE/token; pipe a node:$node token into this script" >&2; exit 1; }
systemctl daemon-reload
systemctl enable service-manager-controller.service >/dev/null
systemctl restart service-manager-controller.service
sleep 1
systemctl is-active --quiet service-manager-controller.service || {
	echo "install-linux: service-manager-controller is not active; journalctl -u service-manager-controller -n 50" >&2
	exit 1
}
log "service-manager-controller active; check with: $DEST doctor"
