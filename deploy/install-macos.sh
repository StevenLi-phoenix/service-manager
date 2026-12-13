#!/usr/bin/env bash
# Install or upgrade service-manager on macOS (mini).
#
#   deploy/install-macos.sh --from <file|http(s) URL> [--sha256 HEX] [--hub URL] [--node mini] [--no-agent]
#
# 1. Fetches the binary into a temp file next to ~/srv/bin/service-manager.
# 2. Verifies it before replacing anything: optional SHA-256, a valid signature whose identifier
#    is app.lishuyu.service-manager and team 88U7V98QAC (the FDA grant is tied to this identity
#    and path), and that it runs (`version --json`).
# 3. Replaces ~/srv/bin/service-manager atomically (rename in the same directory).
# 4. Writes the agent LaunchAgent app.lishuyu.service-manager.agent from the template and
#    (re)starts it. Running services keep going: each `service-manager launch` holds its own inode.
set -euo pipefail

IDENT=app.lishuyu.service-manager
TEAM=88U7V98QAC
LABEL=app.lishuyu.service-manager.agent
DEST_DIR="$HOME/srv/bin"
DEST="$DEST_DIR/service-manager"
HERE="$(cd "$(dirname "$0")" && pwd)"
TEMPLATE="$HERE/macos/$LABEL.plist"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

from="" sha="" hub="http://100.114.202.12:8790" node="mini" agent=1
while [ $# -gt 0 ]; do
	case "$1" in
	--from) from="$2"; shift 2 ;;
	--sha256) sha="$2"; shift 2 ;;
	--hub) hub="$2"; shift 2 ;;
	--node) node="$2"; shift 2 ;;
	--no-agent) agent=0; shift ;;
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

[ "$agent" = 1 ] || exit 0

uid="$(id -u)"
ptmp="$(mktemp "$HOME/Library/LaunchAgents/.$LABEL.XXXXXX")"
trap 'rm -f "$ptmp"' EXIT
sed -e "s|__HOME__|$HOME|g" -e "s|__NODE__|$node|g" -e "s|__HUB__|$hub|g" "$TEMPLATE" >"$ptmp"
plutil -lint "$ptmp" >/dev/null
chmod 644 "$ptmp"
changed=1
if [ -f "$PLIST" ] && cmp -s "$ptmp" "$PLIST"; then
	changed=0
	rm -f "$ptmp"
else
	mv -f "$ptmp" "$PLIST"
fi
trap - EXIT

if launchctl print "gui/$uid/$LABEL" >/dev/null 2>&1; then
	if [ "$changed" = 1 ]; then
		log "plist changed: reloading $LABEL"
		launchctl bootout "gui/$uid/$LABEL" || true
		for _ in $(seq 1 50); do
			launchctl print "gui/$uid/$LABEL" >/dev/null 2>&1 || break
			sleep 0.2
		done
		launchctl bootstrap "gui/$uid" "$PLIST"
	else
		log "restarting $LABEL on the new binary"
		launchctl kickstart -k "gui/$uid/$LABEL"
	fi
else
	launchctl enable "gui/$uid/$LABEL"
	launchctl bootstrap "gui/$uid" "$PLIST"
	log "bootstrapped $LABEL"
fi
log "check with: $DEST doctor"
