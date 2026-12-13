"""Regenerates parity.json from the AMS Python sources (the oracle for the Rust port).

Usage: python3 gen_parity.py <ams-repo>/src > parity.json   (AMS commit ec9baac)
Every case is (input -> what AMS decided); src/controller/sources tests replay them.
"""
import json
import random
import sys

sys.path.insert(0, sys.argv[1])

from ams.events import classify  # noqa: E402
from ams.ops.config import GateConfig, parse  # noqa: E402
from ams.ops.gate import LogGate  # noqa: E402
from ams.ops.observe import logs  # noqa: E402
from ams.ops.text import redact, sanitize, signature  # noqa: E402

LINES = [
    "2024 INFO started",
    "something WARNING here",
    "warn: low disk",
    "DeprecationWarning: x",
    "ERROR: failed",
    "Traceback (most recent call last):",
    "  Traceback (most recent call last):",
    "ValueError: bad thing",
    "  File \"/x.py\", line 12, in <module>",
    "FATAL: cannot bind",
    "DEBUG poll tick",
    "Serving HTTP on 0.0.0.0 port 8000",
    "(Use `node --trace-warnings ...` to show where the warning was created)",
    "(Use `node --trace-deprecation ...` to show where the warning was created)",
    "(node:1) Warning: something odd",
    "WARNING: ERROR-like text",
    "error then fatal",
    "DEBUG ams.svc: tick",
    "INFO kvservice: started",
    "WARNING kvservice: disk almost full",
    "warn ams.sdk: lower case is accepted",
    "ERROR kvservice: boom",
    "CRITICAL kvservice: boom",
    "FATAL kvservice: boom",
    "INFO uvicorn.error: request served",
    "INFO svc: Traceback (most recent call last) in a docstring",
    "INFO [kvservice] kvservice.main: started",
    "ERROR [pool-a] worker.x: exploded",
    "NOTICE foo: hi",
    "ERROR: connection refused",
    '{"level":"debug","msg":"x"}',
    '{"level":"info","msg":"x"}',
    '{"level":"warn","msg":"x"}',
    '{"level":"error","msg":"x"}',
    '{"level":"panic","msg":"x"}',
    '{"level":"fatal","msg":"x"}',
    '{"severity":"WARNING","message":"x"}',
    '{"level":"info","msg":"ERROR: connection refused"}',
    '{"level":"info","logger":"Traceback"}',
    '{"level": ',
    '{"msg":"ERROR here"}',
    '{"level":42}',
    '["level","error"]',
    "plain WARNING line",
    '  {"level":" Error ","msg":"padded"}',
    '{"level":"warn","msg":"dropped invalid upstream items","src":"gdelt-geo","articles":6494,"ts":"2026-10-30T18:30:03Z"}',
    '{"level":"warn","msg":"dropped invalid upstream items","src":"gdelt-geo","articles":7001,"ts":"2026-10-31T01:00:00Z"}',
    '{"level":"warn","msg":"dropped invalid upstream items","src":"other"}',
    '{"level":"error","msg":"upstream 503 after 12 tries","component":"fetch"}',
    '{"level":"error","msg":"x","source":"a","src":"b"}',
    '{"level":"error","msg":"x","src":""}',
    '{"level":"error","msg":"x","src":42}',
    '{"level":"error","msg":42}',
    "{not json",
    "{not json either",
    "2026-10-30 23:48:08,615 WARNING watch: RSS feed for UCQSEAbOs6vsJfy7WN7iYaGQ failed after 4 attempts",
    "2026-10-31 01:02:03,111 WARNING watch: RSS feed for UCpWFwhNVukgTRJGNVOIrfTg failed after 3 attempts",
    "2026-10-30 23:48:08,615 INFO [watch] feed fetch failed (attempt 1/4), retrying in 0.3s",
    "2026-10-31 03:38 [WARNING] registry: stale entry",
    "2026-10-31T03:38:11Z ERROR: disk full",
    "2026-10-31 03:38:11.123 CRITICAL: meltdown",
    "2026-10-31 03:38:11 WARN: short form",
    "2026-10-31 03:38:11 INFO request ERROR in body",
    "2026-10-31 03:38:11 INFOx not a level",
    "ERROR: [youtube] eNabNrWjNPI: This live event will begin in a few moments.",
    "ERROR: [youtube] PvisWSLNBNM: This live event will begin in a few moments.",
    "WARNING: fetch https://www.youtube.com/watch?v=dQw4w9WgXcQ failed",
    "WARNING: fetch https://www.youtube.com/watch?v=abcdefghijk failed",
    "ERROR channel UCabc gone",
    "ERROR channel UCxyz123 gone",
    "ERROR request 127.0.0.1:54312 - \"GET /x HTTP/1.1\" 500",
    "ERROR request 10.0.0.12:80 - \"GET /x HTTP/1.1\" 500",
    "ERROR pid=1234 died",
    "ERROR PID: 99 died",
    "ERROR worker pid 77 died",
    "ERROR commit 0123456789abcdef0123456789abcdef01234567 bad",
    "ERROR commit 1111111111111111111111111111111111111111 bad",
    "ERROR request id deadbeef12 failed",
    "ERROR request id 1234567 failed",
    "ERROR word defaced here",
    "ERROR port 8080 in use",
    "ERROR 5xx from upstream, 3 retries",
    "ERROR at [02/Sep/2026 10:11:12] boom",
    "ERROR at [02/Sep/2026:10:11:12 +0000] boom",
    "ERROR at 10:11:12.345 boom",
    "ERROR ts 1767225600.123456 boom",
    "ERROR    multiple   spaces\tand tabs  ",
    "ERROR " + "very long line " * 40,
    "ERROR Authorization: Bearer abcdefghijklmnop",
    "ERROR key llmgw_0123456789abcdef used",
    "ERROR GET /x?token=supersecretvalue&a=1 SESSDATA=abcd1234 key: hunter2hunter2",
    "ERROR id " + "a" * 40,
    "ERROR jwt eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sigsigsig",
    "watch: feed fetch HTTP Error 404: Not Found (attempt 1/4), retrying in 0.3s",
    "ok \x1b token=zzzzzzzz",
    "ERROR password=<redacted> again",
    "ERROR api-key: abcdefgh",
    "ERROR ghp_ABCDEFGHIJKLMNOP leaked",
    "ERROR Basic dXNlcjpwYXNzd29yZA==",
    "Errors: 0",
    "ERRORS everywhere",
    "error_code=5",
    "my-error: thing",
    "  KeyError: 'x'",
    "Exception: boom",
    "RuntimeException in thread",
    "SEGMENTATION FAULT (core dumped)",
    "segfault at 0",
    "emerg: kernel",
    "Panic! at the disco",
    "trace id 5",
    "Deprecated API used",
    "ERR something",
    "日志 ERROR 中文 123456",
    "ünïcödé WARNING Ünïcode 2026-01-01T00:00:00+05:30",
    "\tERROR tab-led",
    "",
    "   ",
    "INFO: started server",
    "INFO:     127.0.0.1:54312 - \"GET /health HTTP/1.1\" 200 OK",
    "ERROR  kvservice: double space",
    "ERROR\tkvservice: tab sep",
    "ERROR kv service: spaces in name",
    "ERROR [Bad-Tag] x: y",
]

FORMATS = ["auto", "plain", "json", "level-prefix"]

out = {"classify": [], "ops_classify": [], "signature": [], "sanitize": [], "gate": []}
for ln in LINES:
    out["classify"].append({"line": ln, "sev": {f: int(classify(ln, "stderr", f)) for f in FORMATS}})
    svcs = {f: parse({"service": [{"id": "s", "log_format": f}]}).services[0] for f in FORMATS}
    out["ops_classify"].append({"line": ln, "sev": {f: int(logs.classify(svcs[f], ln)) for f in FORMATS}})
    for sid in ("kaorou-daemon", "ga"):
        out["signature"].append({"service": sid, "line": ln, "sig": signature(sid, ln)})
    out["sanitize"].append({"line": ln, "redact": redact(ln), "sanitize": sanitize(ln, 160)})

# LogGate scenarios: random arrival times over a few signatures, plus the AMS unit-test shapes.
rng = random.Random(20261212)
for scenario in range(12):
    g = LogGate({}, GateConfig())
    t = 0.0
    steps = []
    nsig = rng.randint(1, 5)
    for _ in range(rng.randint(50, 400)):
        # mixture of bursts (seconds), normal gaps (minutes) and long silences (hours)
        r = rng.random()
        if r < 0.6:
            t += rng.uniform(0, 30)
        elif r < 0.93:
            t += rng.uniform(60, 1800)
        else:
            t += rng.uniform(3600, 20 * 3600)
        sig = f"s|log|cause-{rng.randrange(nsig)}"
        res = g.observe("s", sig, "x", t)
        steps.append({"sig": sig, "t": t, "emit": None if res is None else [res[0], res[1]]})
    out["gate"].append(steps)
# hist cap: 260 hits ten seconds apart on one signature
g = LogGate({}, GateConfig())
steps = []
for i in range(260):
    t = i * 10.0 + (8 * 3600 if i >= 5 else 0)
    res = g.observe("s", "cap", "x", t)
    steps.append({"sig": "cap", "t": t, "emit": None if res is None else [res[0], res[1]]})
out["gate"].append(steps)

json.dump(out, sys.stdout, ensure_ascii=False, indent=0)
