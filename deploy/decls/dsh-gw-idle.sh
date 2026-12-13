#!/bin/sh
# stop.pre for dsh-gw (service-manager): refuse a stop/restart while an owner turn is running.
# Ported from service-ops services.toml `busy`. A container that is not running cannot be busy.
docker inspect -f "{{.State.Running}}" dsh-gw 2>/dev/null | grep -q true || exit 0
state=$(
docker exec dsh-gw node -e '
const fs = require("fs"), path = require("path"), zlib = require("zlib");
const root = "/data/dsh/sessions/--work--";
let busy = false;
for (const name of fs.existsSync(root) ? fs.readdirSync(root) : []) {
  const file = path.join(root, name, "session.v4.jsonl.zstd");
  if (!fs.existsSync(file) || Date.now() - fs.statSync(file).mtimeMs > 20 * 60 * 1000) continue;
  const rows = zlib.zstdDecompressSync(fs.readFileSync(file)).toString().trim().split("\n").map(l => { try { return JSON.parse(l) } catch { return {} } });
  const lastUser = rows.findLast(r => r.type === "user/message" && r.data?.source?.kind === "user")?.seq ?? -1;
  const lastEnd = rows.findLast(r => r.type === "turn/end")?.seq ?? -1;
  if (lastUser > lastEnd) busy = true;
}
console.log(busy ? "BUSY" : "IDLE");'
) || exit 0
[ "$state" = BUSY ] && { echo "dsh-gw is in the middle of an owner turn; retry when it ends"; exit 1; }
exit 0
