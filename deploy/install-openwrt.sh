#!/bin/sh
# Install or upgrade service-manager on openwrt (NY N1; BusyBox ash, procd). Run as root.
#
#   sh install-openwrt.sh --from <file|http(s) URL> [--sha256 HEX] [--role hub,agent]
#
# Copy this script and the openwrt/ directory next to it (e.g. to /tmp/sm-deploy/). Fetches the
# binary into a temp file in /usr/bin, checks the SHA-256 (optional) and that it runs, renames it
# over /usr/bin/service-manager (atomic), installs the procd init scripts for the chosen roles,
# enables and (re)starts them. Data: /mnt/mmcblk2p4/service-manager/{hub,agent} on the eMMC data partition.
set -euo pipefail

DEST_DIR=/usr/bin
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"

from="" sha="" role="hub,agent"
while [ $# -gt 0 ]; do
	case "$1" in
	--from) from="$2"; shift 2 ;;
	--sha256) sha="$2"; shift 2 ;;
	--role) role="$2"; shift 2 ;;
	-h | --help) sed -n '2,10p' "$0"; exit 0 ;;
	*) echo "install-openwrt: unknown argument $1" >&2; exit 2 ;;
	esac
done
[ -n "$from" ] || { echo "install-openwrt: --from <file|URL> is required" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "install-openwrt: run as root" >&2; exit 2; }
[ -f /etc/openwrt_release ] || { echo "install-openwrt: not OpenWrt; use install-linux.sh" >&2; exit 2; }
grep -q ' /mnt/mmcblk2p4 ' /proc/mounts || { echo "install-openwrt: /mnt/mmcblk2p4 (eMMC data partition) is not mounted" >&2; exit 1; }

log() { printf 'install-openwrt: %s\n' "$*"; }

tmp="$DEST_DIR/.service-manager.new.$$"
rm -f "$tmp"
trap 'rm -f "$tmp"' EXIT
case "$from" in
http://* | https://*)
	log "downloading $from"
	if command -v curl >/dev/null; then curl -fsSL -o "$tmp" "$from"; else uclient-fetch -q -O "$tmp" "$from"; fi
	;;
*) log "copying $from"; cp "$from" "$tmp" ;;
esac
chmod 755 "$tmp"
if [ -n "$sha" ]; then
	got="$(sha256sum "$tmp" | awk '{print $1}')"
	[ "$got" = "$sha" ] || { echo "install-openwrt: SHA-256 mismatch: got $got, want $sha" >&2; exit 1; }
	log "sha256 ok"
fi
"$tmp" version --json >/dev/null || { echo "install-openwrt: the new binary does not run here (want aarch64-unknown-linux-musl)" >&2; exit 1; }
mv -f "$tmp" "$DEST"
trap - EXIT
log "installed $("$DEST" version) at $DEST"

for r in $(echo "$role" | tr ',' ' '); do
	case "$r" in
	hub | agent) ;;
	*) echo "install-openwrt: unknown role $r (hub, agent)" >&2; exit 2 ;;
	esac
	name="service-manager-$r"
	mkdir -p "/mnt/mmcblk2p4/service-manager/$r"
	chmod 700 "/mnt/mmcblk2p4/service-manager/$r"
	if [ "$r" = agent ] && [ ! -s /mnt/mmcblk2p4/service-manager/agent/token ]; then
		# The hub runs on this box: mint the node token locally and hand it straight to the agent.
		"$DEST" hub token create --scope node:openwrt --name agent-openwrt --data /mnt/mmcblk2p4/service-manager/hub |
			"$DEST" agent install --hub http://127.0.0.1:8790 --node openwrt --state /mnt/mmcblk2p4/service-manager/agent --no-load
		# The hub is local: a small spool is enough and keeps eMMC use bounded.
		sed -i "s/^spool_max_bytes.*/spool_max_bytes = 8388608/" /mnt/mmcblk2p4/service-manager/agent/agent.toml
		log "agent token minted and agent.toml written"
	fi
	cp "$HERE/openwrt/$name.init" "/etc/init.d/$name.new"
	chmod 755 "/etc/init.d/$name.new"
	mv -f "/etc/init.d/$name.new" "/etc/init.d/$name"
	"/etc/init.d/$name" enable
	"/etc/init.d/$name" restart
	log "$name enabled and restarted"
done
sleep 2
for r in $(echo "$role" | tr ',' ' '); do
	if ubus call service list "{\"name\":\"service-manager-$r\"}" 2>/dev/null | grep -q '"running": true'; then
		log "service-manager-$r running"
	else
		echo "install-openwrt: service-manager-$r is not running; logread -e service-manager" >&2
		exit 1
	fi
done
