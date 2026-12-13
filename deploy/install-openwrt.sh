#!/bin/sh
# Install or upgrade service-manager on openwrt (NY N1; BusyBox ash, procd). Run as root.
#
#   sh install-openwrt.sh --from <file|http(s) URL> [--sha256 HEX] [--role hub,controller]
#                         [--node NAME] [--hub URL] [--mount DIR] [--data-root DIR] [< token]
#
# Defaults fit the hub box (openwrt, NY N1): node openwrt, hub http://127.0.0.1:8790, data on the
# eMMC data partition /mnt/mmcblk2p4/service-manager, and the controller token minted locally.
# Another OpenWrt node (e.g. openwrt-1) runs only the controller and gets its node token on stdin:
#   ssh root@<hub box> 'service-manager hub token create --scope node:<name> …' |
#     ssh root@<node> 'sh install-openwrt.sh --from … --role controller --node <name>
#       --hub http://service-manager-hub.tailc2559b.ts.net --mount /mnt/data --data-root /mnt/data/service-manager'
#
#
# Copy this script and the openwrt/ directory next to it (e.g. to /tmp/sm-deploy/). Fetches the
# binary into a temp file in /usr/bin, checks the SHA-256 (optional) and that it runs, renames it
# over /usr/bin/service-manager (atomic), installs the procd init scripts for the chosen roles,
# enables and (re)starts them. Data: /mnt/mmcblk2p4/service-manager/{hub,controller} on the eMMC data partition.
set -euo pipefail

DEST_DIR=/usr/bin
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"

from="" sha="" role="hub,controller" node=openwrt hub=http://127.0.0.1:8790 mount=/mnt/mmcblk2p4 root=/mnt/mmcblk2p4/service-manager
while [ $# -gt 0 ]; do
	case "$1" in
	--from) from="$2"; shift 2 ;;
	--sha256) sha="$2"; shift 2 ;;
	--role) role="$2"; shift 2 ;;
	--node) node="$2"; shift 2 ;;
	--hub) hub="$2"; shift 2 ;;
	--mount) mount="$2"; shift 2 ;;
	--data-root) root="$2"; shift 2 ;;
	-h | --help) sed -n '2,10p' "$0"; exit 0 ;;
	*) echo "install-openwrt: unknown argument $1" >&2; exit 2 ;;
	esac
done
[ -n "$from" ] || { echo "install-openwrt: --from <file|URL> is required" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "install-openwrt: run as root" >&2; exit 2; }
[ -f /etc/openwrt_release ] || { echo "install-openwrt: not OpenWrt; use install-linux.sh" >&2; exit 2; }
grep -q " $mount " /proc/mounts || { echo "install-openwrt: $mount (data partition) is not mounted" >&2; exit 1; }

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
	hub | controller) ;;
	*) echo "install-openwrt: unknown role $r (hub, controller)" >&2; exit 2 ;;
	esac
	name="service-manager-$r"
	if [ "$r" = controller ]; then
		# Migration from the pre-rename agent: exactly /etc/init.d/service-manager-agent and its
		# state directory (spool, token, agent.toml → controller.toml).
		if [ -f /etc/init.d/service-manager-agent ]; then
			/etc/init.d/service-manager-agent stop || true
			/etc/init.d/service-manager-agent disable || true
			rm -f /etc/init.d/service-manager-agent
			log "stopped, disabled and removed /etc/init.d/service-manager-agent"
		fi
		old="$root/agent" new="$root/controller"
		if [ -d "$old" ] && [ ! -e "$new" ]; then
			mv "$old" "$new"
			log "moved $old to $new"
		fi
		if [ -f "$new/agent.toml" ] && [ ! -f "$new/controller.toml" ]; then
			mv "$new/agent.toml" "$new/controller.toml"
			log "moved agent.toml to controller.toml"
		fi
	fi
	mkdir -p "$root/$r"
	chmod 700 "$root/$r"
	if [ "$r" = controller ] && [ ! -s "$root/controller/token" ]; then
		if [ -d "$root/hub" ] && [ "$hub" = http://127.0.0.1:8790 ]; then
			# The hub runs on this box: mint the node token locally and hand it straight to the controller.
			"$DEST" hub token create --scope "node:$node" --name "controller-$node" --data "$root/hub" |
				"$DEST" controller install --hub "$hub" --node "$node" --state "$root/controller" --no-load
			# The hub is local: a small spool is enough and keeps flash use bounded.
			sed -i "s/^spool_max_bytes.*/spool_max_bytes = 8388608/" "$root/controller/controller.toml"
			log "controller token minted and controller.toml written"
		else
			# Remote hub: the node:$node token comes on stdin.
			"$DEST" controller install --hub "$hub" --node "$node" --state "$root/controller" --no-load
			[ -s "$root/controller/token" ] || { echo "install-openwrt: no token; pipe a node:$node token into this script" >&2; exit 1; }
			log "controller.toml written for node $node (hub $hub)"
		fi
	fi
	sed -e "s#/mnt/mmcblk2p4/service-manager#$root#g" -e "s#/mnt/mmcblk2p4#$mount#g" "$HERE/openwrt/$name.init" >"/etc/init.d/$name.new"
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
