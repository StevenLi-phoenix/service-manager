#!/usr/bin/env bash
# Install or upgrade service-manager on macOS (mini).
#
#   deploy/install-macos.sh --from <file|http(s) URL> [--sha256 HEX] [--hub URL] [--node mini] [--no-controller]
#
# 1. Fetches the binary into a temp file next to ~/srv/bin/service-manager.
# 2. Verifies it before replacing anything: optional SHA-256, a valid signature whose identifier
#    is app.lishuyu.service-manager and team 88U7V98QAC (the FDA grant is tied to this identity
#    and path), and that it runs (`version --json`).
# 3. Replaces ~/srv/bin/service-manager atomically (rename in the same directory).
# 4. Writes the controller LaunchAgent app.lishuyu.service-manager.controller from the template and
#    (re)starts it. Running services keep going: each `service-manager launch` holds its own inode.
set -euo pipefail

IDENT=app.lishuyu.service-manager
TEAM=88U7V98QAC
LABEL=app.lishuyu.service-manager.controller
DEST_DIR="$HOME/srv/bin"
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

from="" sha="" hub="http://service-manager-hub.tailc2559b.ts.net" node="mini" controller=1
while [ $# -gt 0 ]; do
	case "$1" in
	--from) from="$2"; shift 2 ;;
	--sha256) sha="$2"; shift 2 ;;
	--hub) hub="$2"; shift 2 ;;
	--node) node="$2"; shift 2 ;;
	--no-controller) controller=0; shift ;;
	-h | --help) sed -n '2,13p' "$0"; exit 0 ;;
	*) echo "install-macos: unknown argument $1" >&2; exit 2 ;;
	esac
done
[ -n "$from" ] || { echo "install-macos: --from <file|URL> is required" >&2; exit 2; }
[ "$(uname -s)" = Darwin ] || { echo "install-macos: this is for macOS" >&2; exit 2; }

log() { printf 'install-macos: %s\n' "$*"; }

mkdir -p "$DEST_DIR" "$HOME/srv/logs/service-manager" "$HOME/Library/LaunchAgents"
tmp="$(mktemp "$DEST_DIR/.service-manager.new.XXXXXX")"
trap 'rm -f "$tmp"' EXIT

case "$from" in
http://* | https://*) log "downloading $from"; curl -fsSL --retry 3 -o "$tmp" "$from" ;;
*) log "copying $from"; cp "$from" "$tmp" ;;
esac
chmod 755 "$tmp"

if [ -n "$sha" ]; then
	got="$(shasum -a 256 "$tmp" | awk '{print $1}')"
	[ "$got" = "$sha" ] || { echo "install-macos: SHA-256 mismatch: got $got, want $sha" >&2; exit 1; }
	log "sha256 ok"
fi

codesign --verify --strict "$tmp" || { echo "install-macos: signature invalid; sign it as in README before installing" >&2; exit 1; }
info="$(codesign -dv "$tmp" 2>&1)"
id="$(printf '%s\n' "$info" | sed -n 's/^Identifier=//p')"
team="$(printf '%s\n' "$info" | sed -n 's/^TeamIdentifier=//p')"
if [ "$id" != "$IDENT" ] || [ "$team" != "$TEAM" ]; then
	echo "install-macos: identity is '$id' team '$team'; expected $IDENT team $TEAM (the FDA grant would not apply)" >&2
	exit 1
fi
log "signature ok ($id, team $team)"
"$tmp" version --json >/dev/null || { echo "install-macos: the new binary does not run" >&2; exit 1; }

old="none"
[ -x "$DEST" ] && old="$("$DEST" version 2>/dev/null || echo unknown)"
mv -f "$tmp" "$DEST"
trap - EXIT
log "installed $("$DEST" version) at $DEST (was: $old)"

[ "$controller" = 1 ] || exit 0

# controller.toml, token (stdin; empty stdin keeps an existing token) and the LaunchAgent plist
# (ProgramArguments [~/srv/bin/service-manager, controller]) come from `service-manager controller install`.
uid="$(id -u)"
# Migration from the pre-rename agent: exactly app.lishuyu.service-manager.agent (never the
# per-service labels app.lishuyu.service-manager.<id>), and its agent.toml.
OLD_LABEL=app.lishuyu.service-manager.agent
OLD_PLIST="$HOME/Library/LaunchAgents/$OLD_LABEL.plist"
if launchctl print "gui/$uid/$OLD_LABEL" >/dev/null 2>&1; then
	log "booting out the old $OLD_LABEL"
	launchctl bootout "gui/$uid/$OLD_LABEL" || true
	for _ in $(seq 1 50); do
		launchctl print "gui/$uid/$OLD_LABEL" >/dev/null 2>&1 || break
		sleep 0.2
	done
fi
[ -f "$OLD_PLIST" ] && { rm -f "$OLD_PLIST"; log "removed $OLD_PLIST"; }
STATE="${SERVICE_MANAGER_STATE_DIR:-$HOME/.local/state/service-manager}"
if [ -f "$STATE/agent.toml" ] && [ ! -f "$STATE/controller.toml" ]; then
	mv "$STATE/agent.toml" "$STATE/controller.toml"
	log "moved $STATE/agent.toml to controller.toml"
fi
if [ -t 0 ]; then
	"$DEST" controller install --hub "$hub" --node "$node" --bin "$DEST" --no-load </dev/null
else
	"$DEST" controller install --hub "$hub" --node "$node" --bin "$DEST" --no-load
fi
plutil -lint "$PLIST" >/dev/null
if launchctl print "gui/$uid/$LABEL" >/dev/null 2>&1; then
	log "reloading $LABEL on the new binary"
	launchctl bootout "gui/$uid/$LABEL" || true
	for _ in $(seq 1 50); do
		launchctl print "gui/$uid/$LABEL" >/dev/null 2>&1 || break
		sleep 0.2
	done
fi
launchctl enable "gui/$uid/$LABEL"
launchctl bootstrap "gui/$uid" "$PLIST"
log "bootstrapped $LABEL; check with: $DEST doctor"
