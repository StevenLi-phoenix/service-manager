#!/bin/bash
# Factorio dedicated server launcher for service-manager (id: factorio).
set -euo pipefail
D=/Users/lishuyu/srv/var/factorio
BIN=/Users/lishuyu/srv/opt/factorio/current/factorio.app/Contents/MacOS/factorio
: "${FACTORIO_RCON_PASSWORD:?FACTORIO_RCON_PASSWORD secret missing}"
echo "factorio run.sh: $("$BIN" --version | head -1); latest save: $(ls -t "$D"/saves/*.zip | head -1)"
exec "$BIN" -c "$D/config.ini" --mod-directory "$D/mods" \
  --start-server-load-latest \
  --server-settings "$D/server-settings.json" \
  --server-adminlist "$D/server-adminlist.json" \
  --port 34197 \
  --rcon-bind 127.0.0.1:27015 --rcon-password "$FACTORIO_RCON_PASSWORD"
