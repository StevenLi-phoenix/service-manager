//! Command implementations. Query commands pass the hub's JSON through unchanged with `--json`
//! (the hub defines those field names); commands whose output the CLI builds itself (`secret`,
//! `apply` validation, `doctor`) document their shapes here.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};

use super::config::Hub;
use super::table::Table;
use super::{field, items, parse_args, print_json, CtlError};
use crate::model::spec::{NodeSpec, ServiceSpec};
use crate::util::valid_id;

pub fn run(cmd: &str, p: &mut lexopt::Parser) -> Result<(), CtlError> {
    match cmd {
        "status" => status(p),
        "state" => passthrough(p, "/v1/state"),
        "nodes" => nodes(p),
        "services" => services(p),
        "start" | "stop" | "restart" => operate(cmd, p),
        "logs" => logs(p),
        "events" => super::events::run(p),
        "alerts" => alerts(p),
        "ack" => ack(p),
        "silence" => silence(p),
        "apply" => apply(p),
        "rm" => rm(p),
        "secret" => secret(p),
        "metrics" => metrics(p),
        "processes" | "top" => processes(p),
        "doctor" => super::doctor::run(p),
        other => Err(CtlError::Usage(format!("unknown command {other:?}; try `service-manager help`"))),
    }
}

fn need_id(a: &super::Args, what: &str) -> Result<String, CtlError> {
    match a.pos.as_slice() {
        [id] if valid_id(id) => Ok(id.clone()),
        [id] => Err(CtlError::Usage(format!("{what}: {id:?} is not a service id (^[a-z][a-z0-9-]{{0,31}}$)"))),
        [] => Err(CtlError::Usage(format!("{what} needs a service id; list them with `service-manager services`"))),
        more => Err(CtlError::Usage(format!("{what} takes one service id, got {more:?}"))),
    }
}

fn no_pos(a: &super::Args, what: &str) -> Result<(), CtlError> {
    if a.pos.is_empty() {
        Ok(())
    } else {
        Err(CtlError::Usage(format!("{what} takes no positional arguments (got {:?})", a.pos)))
    }
}

fn passthrough(p: &mut lexopt::Parser, path: &str) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    no_pos(&a, path)?;
    let v = Hub::connect(&a)?.get(path, &[])?;
    print_json(&v, a.json());
    Ok(())
}

fn status(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    no_pos(&a, "status")?;
    let v = Hub::connect(&a)?.get("/v1/state", &[])?;
    if a.json() {
        print_json(&v, true);
        return Ok(());
    }
    print_nodes(&items(&v, &["nodes"]));
    let svcs = items(&v, &["services"]);
    if !svcs.is_empty() {
        println!();
        print_services(&svcs);
    }
    let alerts = items(&v, &["alerts", "active_alerts"]);
    println!();
    if alerts.is_empty() {
        println!("no active alerts");
    } else {
        print_alerts(&alerts);
    }
    Ok(())
}

fn print_nodes(nodes: &[Value]) {
    let mut t = Table::new(&["node", "connectivity", "freshness", "last seen", "controller", "platform"]);
    for n in nodes {
        t.row(vec![
            field(n, &["name", "node", "id"]),
            field(n, &["connectivity", "status", "state"]),
            field(n, &["freshness"]),
            field(n, &["last_seen", "last_seen_ms", "last_push_ms"]),
            field(n, &["controller_version", "version"]),
            match (n.get("platform").and_then(|p| p.get("os")), n.get("platform").and_then(|p| p.get("arch"))) {
                (Some(os), Some(arch)) => format!("{}/{}", os.as_str().unwrap_or("?"), arch.as_str().unwrap_or("?")),
                _ => field(n, &["os"]),
            },
        ]);
    }
    if t.is_empty() {
        println!("no nodes have registered yet");
    } else {
        t.print();
    }
}

fn print_services(svcs: &[Value]) {
    let jobs = svcs.iter().any(|s| s["schedule"].is_object());
    let mut head = vec!["service", "node", "desired", "runtime", "health", "restarts", "pid"];
    if jobs {
        head.push("last success");
    }
    let mut t = Table::new(&head);
    for s in svcs {
        let mut row = vec![
            field(s, &["id"]),
            field(s, &["node"]),
            field(s, &["desired"]),
            field(s, &["runtime_state", "state"]),
            field(s, &["health"]),
            field(s, &["restarts"]),
            field(s, &["pid"]),
        ];
        if jobs {
            row.push(s["last_success_ms"].as_i64().map(crate::util::rfc3339).unwrap_or_else(|| "-".into()));
        }
        t.row(row);
    }
    if t.is_empty() {
        println!("no services");
    } else {
        t.print();
    }
}

fn print_alerts(alerts: &[Value]) {
    let mut t = Table::new(&["fingerprint", "state", "severity", "rule", "labels", "since", "ack"]);
    for x in alerts {
        t.row(vec![
            field(x, &["fingerprint", "fp"]),
            field(x, &["state"]),
            field(x, &["severity"]),
            field(x, &["rule_id", "rule"]),
            field(x, &["labels"]),
            field(x, &["started_at", "since"]),
            field(x, &["acked_by"]),
        ]);
    }
    t.print();
}

fn nodes(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    no_pos(&a, "nodes")?;
    let v = Hub::connect(&a)?.get("/v1/nodes", &[])?;
    if a.json() {
        print_json(&v, true);
    } else {
        print_nodes(&items(&v, &["nodes"]));
    }
    Ok(())
}

fn services(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["node"], &[])?;
    no_pos(&a, "services")?;
    let q: Vec<(&str, String)> = a.val("node").map(|n| vec![("node", n.to_string())]).unwrap_or_default();
    let v = Hub::connect(&a)?.get("/v1/services", &q)?;
    if a.json() {
        print_json(&v, true);
    } else {
        print_services(&items(&v, &["services"]));
    }
    Ok(())
}

fn operate(op: &str, p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    let id = need_id(&a, op)?;
    let v = Hub::connect(&a)?.post(&format!("/v1/services/{id}/{op}"), &[], &json!({}))?;
    if a.json() {
        print_json(&v, true);
    } else {
        let status = field(&v, &["status", "result"]);
        let msg = field(&v, &["message"]);
        println!("{op} {id}: {status}{}", if msg == "-" { String::new() } else { format!(" — {msg}") });
        println!("follow progress with `service-manager events -f --service {id}`");
    }
    Ok(())
}

fn logs(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["tail|n", "since", "grep"], &[])?;
    let id = need_id(&a, "logs")?;
    let tail = a.num::<u32>("tail")?.unwrap_or(200);
    let since_ms = match a.val("since") {
        Some(s) => Some(super::parse_since_ms(s).ok_or_else(|| CtlError::Usage(format!("--since {s:?}: expected 30m, 6h, 2d, an RFC 3339 UTC time or Unix ms")))?),
        None => None,
    };
    let mut q = vec![("tail", tail.to_string())];
    if let Some(s) = since_ms {
        q.push(("since", s.to_string()));
    }
    if let Some(g) = a.val("grep") {
        q.push(("grep", g.to_string()));
    }
    let body = json!({"tail": tail, "since_ms": since_ms, "grep": a.val("grep")});
    let v = Hub::connect(&a)?.post(&format!("/v1/services/{id}/logs"), &q, &body)?;
    if a.json() {
        print_json(&v, true);
    } else if let Some(t) = v.get("text").and_then(Value::as_str) {
        print!("{t}");
        if !t.ends_with('\n') && !t.is_empty() {
            println!();
        }
    } else if let Some(lines) = v.get("lines").and_then(Value::as_array) {
        for l in lines {
            match l {
                Value::String(s) => println!("{s}"),
                other => println!("{}", field(other, &["line", "text"])),
            }
        }
    } else {
        print_json(&v, false);
    }
    Ok(())
}

fn alerts(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["state"], &[])?;
    no_pos(&a, "alerts")?;
    let q: Vec<(&str, String)> = a.val("state").map(|s| vec![("state", s.to_string())]).unwrap_or_default();
    let v = Hub::connect(&a)?.get("/v1/alerts", &q)?;
    if a.json() {
        print_json(&v, true);
    } else {
        let list = items(&v, &["alerts"]);
        if list.is_empty() {
            println!("no alerts");
        } else {
            print_alerts(&list);
        }
    }
    Ok(())
}

fn ack(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    let fp = match a.pos.as_slice() {
        [fp] => fp.clone(),
        _ => return Err(CtlError::Usage("ack needs one alert fingerprint; see `service-manager alerts`".into())),
    };
    let v = Hub::connect(&a)?.post(&format!("/v1/alerts/{}/ack", super::http::enc(&fp)), &[], &json!({}))?;
    if a.json() {
        print_json(&v, true);
    } else {
        println!("acknowledged {fp}");
    }
    Ok(())
}

/// `silence add <match> <duration> <reason>` where match is `node=mini,service=asr,rule=...`.
fn silence(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    let hub = || Hub::connect(&a);
    match a.pos.first().map(String::as_str) {
        Some("add") => {
            let [_, m, dur, reason @ ..] = a.pos.as_slice() else {
                return Err(CtlError::Usage("silence add <node=..,service=..,rule=..> <duration e.g. 30m> <reason>".into()));
            };
            let mut matchers = serde_json::Map::new();
            for kv in m.split(',') {
                let (k, v) = kv.split_once('=').ok_or_else(|| CtlError::Usage(format!("matcher {kv:?}: expected key=value")))?;
                if !["node", "service", "rule", "rule_id", "severity", "type"].contains(&k) {
                    return Err(CtlError::Usage(format!("matcher key {k:?}: expected node, service, rule, severity or type")));
                }
                matchers.insert(k.to_string(), Value::String(v.to_string()));
            }
            let secs = super::parse_duration_s(dur).ok_or_else(|| CtlError::Usage(format!("duration {dur:?}: expected e.g. 30m, 2h")))?;
            if reason.is_empty() {
                return Err(CtlError::Usage("silence add needs a reason (shown to whoever reads the alert)".into()));
            }
            let now = crate::util::now_ms();
            let body = json!({"matchers": matchers, "duration_s": secs, "starts_at_ms": now, "ends_at_ms": now + secs * 1000, "reason": reason.join(" ")});
            let v = hub()?.post("/v1/silences", &[], &body)?;
            if a.json() {
                print_json(&v, true);
            } else {
                println!("silence {} until {}", field(&v, &["id"]), crate::util::rfc3339(now + secs * 1000));
            }
        }
        Some("list") | None => {
            let v = hub()?.get("/v1/silences", &[])?;
            if a.json() {
                print_json(&v, true);
            } else {
                let mut t = Table::new(&["id", "matchers", "ends", "reason", "by"]);
                for s in items(&v, &["silences"]) {
                    t.row(vec![field(&s, &["id"]), field(&s, &["matchers"]), field(&s, &["ends_at", "ends_at_ms"]), field(&s, &["reason"]), field(&s, &["created_by", "by"])]);
                }
                if t.is_empty() {
                    println!("no silences");
                } else {
                    t.print();
                }
            }
        }
        Some("rm") => {
            let [_, id] = a.pos.as_slice() else {
                return Err(CtlError::Usage("silence rm <id>; list ids with `service-manager silence list`".into()));
            };
            let v = hub()?.delete(&format!("/v1/silences/{}", super::http::enc(id)))?;
            if a.json() {
                print_json(&v, true);
            } else {
                println!("removed silence {id}");
            }
        }
        Some(other) => return Err(CtlError::Usage(format!("silence {other:?}: expected add, list or rm"))),
    }
    Ok(())
}

/// Declarations found under a file or directory.
#[derive(Debug, Default)]
pub struct Decls {
    pub services: Vec<ServiceSpec>,
    pub nodes: Vec<NodeSpec>,
    pub files: Vec<PathBuf>,
}

/// Reads one `.toml`/`.json` file or every such file below a directory, and validates each
/// service declaration locally. A table with `id` is a service; one without is a node.
pub fn load_decls(path: &Path) -> Result<Decls, String> {
    let mut files = Vec::new();
    collect_files(path, &mut files).map_err(|e| format!("{}: {e}", path.display()))?;
    if files.is_empty() {
        return Err(format!("{}: no .toml or .json declarations found", path.display()));
    }
    files.sort();
    let mut d = Decls::default();
    let mut seen = std::collections::BTreeSet::new();
    for f in &files {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        let v: Value = if f.extension().is_some_and(|e| e == "json") {
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", f.display()))?
        } else {
            let t: toml::Value = toml::from_str(&text).map_err(|e| format!("{}: {e}", f.display()))?;
            serde_json::to_value(t).map_err(|e| format!("{}: {e}", f.display()))?
        };
        if v.get("id").is_some() {
            let s: ServiceSpec = serde_json::from_value(v).map_err(|e| format!("{}: {e}", f.display()))?;
            s.validate().map_err(|e| format!("{}: {e}", f.display()))?;
            if !seen.insert(s.id.clone()) {
                return Err(format!("{}: service {} is declared twice", f.display(), s.id));
            }
            d.services.push(s);
        } else {
            let n: NodeSpec = serde_json::from_value(v).map_err(|e| format!("{}: {e}", f.display()))?;
            if n.node.is_empty() {
                return Err(format!("{}: node is empty", f.display()));
            }
            d.nodes.push(n);
        }
    }
    d.files = files;
    Ok(d)
}

fn collect_files(p: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let md = std::fs::metadata(p)?;
    if md.is_file() {
        out.push(p.to_path_buf());
        return Ok(());
    }
    for e in std::fs::read_dir(p)? {
        let e = e?;
        let path = e.path();
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if e.file_type()?.is_dir() {
            collect_files(&path, out)?;
        } else if path.extension().is_some_and(|x| x == "toml" || x == "json") {
            out.push(path);
        }
    }
    Ok(())
}

/// `POST /v1/apply` bodies: the hub takes one declaration per request (node declarations first,
/// so a service's node exists before the service is applied).
pub fn apply_bodies(d: &Decls) -> Vec<Value> {
    d.nodes.iter().map(|n| json!(n)).chain(d.services.iter().map(|s| json!(s))).collect()
}

fn apply(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["file|f"], &["dry-run"])?;
    no_pos(&a, "apply")?;
    let path = a.val("file").ok_or_else(|| CtlError::Usage("apply needs -f <file or directory>".into()))?;
    let d = load_decls(Path::new(path)).map_err(|e| CtlError::failed(format!("invalid declaration: {e}"), "fix the file and run apply again; nothing was sent"))?;
    let q: Vec<(&str, String)> = if a.flag("dry-run") { vec![("dry_run", "1".into())] } else { Vec::new() };
    let hub = Hub::connect(&a)?;
    let mut changes = Vec::new();
    for body in apply_bodies(&d) {
        changes.push(hub.post("/v1/apply", &q, &body)?);
    }
    let v = json!({ "changes": changes });
    if a.json() {
        print_json(&v, true);
    } else {
        println!(
            "{} {} service(s), {} node declaration(s) from {} file(s)",
            if a.flag("dry-run") { "would apply" } else { "applied" },
            d.services.len(),
            d.nodes.len(),
            d.files.len()
        );
        let changes = items(&v, &["changes", "results", "items"]);
        if changes.is_empty() {
            print_json(&v, false);
        } else {
            let mut t = Table::new(&["kind", "id", "change", "revision"]);
            for c in &changes {
                let change = if c["created"] == true {
                    "created"
                } else if c["changed"] == true {
                    "changed"
                } else {
                    "unchanged"
                };
                t.row(vec![field(c, &["kind"]), field(c, &["id", "node"]), change.to_string(), field(c, &["revision", "current_revision"])]);
            }
            t.print();
        }
    }
    Ok(())
}

fn rm(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &[], &[])?;
    let id = need_id(&a, "rm")?;
    let v = Hub::connect(&a)?.delete(&format!("/v1/services/{id}"))?;
    if a.json() {
        print_json(&v, true);
    } else {
        println!("removed {id} (the controller unloads it; logs are kept)");
    }
    Ok(())
}

/// Strips one trailing newline (like AMS `secret set`), rejects empty values and NUL bytes.
pub fn normalize_secret(mut v: Vec<u8>) -> Result<Vec<u8>, String> {
    if v.ends_with(b"\r\n") {
        v.truncate(v.len() - 2);
    } else if v.ends_with(b"\n") {
        v.truncate(v.len() - 1);
    }
    if v.is_empty() {
        return Err("secret value is empty (after stripping one trailing newline)".into());
    }
    if v.contains(&0) {
        return Err("secret value contains a NUL byte; it cannot be an environment value".into());
    }
    Ok(v)
}

/// `secret set <id> <NAME>` (value from stdin only) and `secret check <id> [--local [--decl FILE]]`.
/// Output: set → `{"ok":true,"id","name","bytes"}`; check --local →
/// `{"id","declared":[..],"present":[..],"missing":[..],"bad_mode":[..]}`.
fn secret(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["decl"], &["local"])?;
    match a.pos.as_slice() {
        [sub, id, name] if sub == "set" => {
            if !valid_id(id) {
                return Err(CtlError::Usage(format!("{id:?} is not a service id")));
            }
            if !crate::launch::valid_secret_name(name) {
                return Err(CtlError::Usage(format!("{name:?}: secret names match ^[A-Z_][A-Z0-9_]*$")));
            }
            let mut stdin = std::io::stdin();
            if stdin.is_terminal() {
                eprintln!("reading the value of {name} from stdin (not echoed to any log); end with Ctrl-D");
            }
            let mut buf = Vec::new();
            stdin.read_to_end(&mut buf).map_err(|e| CtlError::failed(format!("stdin: {e}"), ""))?;
            let v = normalize_secret(buf).map_err(|e| CtlError::failed(e, "pipe the value in: `printf %s \"$VALUE\" | service-manager secret set <id> <NAME>`"))?;
            let n = v.len();
            let body = json!({"value_b64": base64::engine::general_purpose::STANDARD.encode(&v)});
            drop(v);
            let r = Hub::connect(&a)?.post(&format!("/v1/secrets/{id}/{name}"), &[], &body)?;
            if a.json() {
                println!("{}", json!({"ok": true, "id": id, "name": name, "bytes": n, "hub": r}));
            } else {
                println!("stored {name} for {id} ({n} bytes); check with `service-manager secret check {id}`");
            }
            Ok(())
        }
        [sub, id] if sub == "check" => {
            if !valid_id(id) {
                return Err(CtlError::Usage(format!("{id:?} is not a service id")));
            }
            if a.flag("local") {
                return secret_check_local(id, a.val("decl"), a.json());
            }
            let v = Hub::connect(&a)?.get(&format!("/v1/secrets/{id}"), &[])?;
            if a.json() {
                print_json(&v, true);
            } else {
                print_secret_check(id, &v);
            }
            let missing = v.get("missing").and_then(Value::as_array).map(|m| !m.is_empty()).unwrap_or(false);
            if missing {
                return Err(CtlError::failed(format!("{id}: secrets missing"), format!("set each with `printf %s \"$VALUE\" | service-manager secret set {id} <NAME>`")));
            }
            Ok(())
        }
        _ => Err(CtlError::Usage("secret set <id> <NAME>  (value on stdin) | secret check <id> [--local [--decl FILE]]".into())),
    }
}

fn print_secret_check(id: &str, v: &Value) {
    let list = |k: &str| v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    println!("{id}: declared [{}]", list("declared"));
    println!("  present [{}]", list("present"));
    println!("  missing [{}]", list("missing"));
    let bad = list("bad_mode");
    if !bad.is_empty() {
        println!("  not 0600 [{bad}]");
    }
}

/// Checks this machine's secret store against the declared names (default declaration:
/// `<state>/imported-ams/services/<id>.toml`, written by `import-ams`). Never reads values.
fn secret_check_local(id: &str, decl: Option<&str>, json_out: bool) -> Result<(), CtlError> {
    use std::os::unix::fs::MetadataExt;
    let decl_path = decl.map(PathBuf::from).unwrap_or_else(|| crate::paths::state_dir().join("imported-ams/services").join(format!("{id}.toml")));
    let d = load_decls(&decl_path).map_err(|e| CtlError::failed(e, "pass --decl <file> or run `service-manager import-ams` first"))?;
    let spec = d.services.iter().find(|s| s.id == id).ok_or_else(|| CtlError::failed(format!("{}: no declaration for {id}", decl_path.display()), ""))?;
    let dir = crate::paths::secret_dir(id);
    let (mut present, mut missing, mut bad) = (Vec::new(), Vec::new(), Vec::new());
    for n in &spec.exec.secrets {
        match std::fs::metadata(dir.join(n)) {
            Ok(m) if m.is_file() && m.len() > 0 => {
                if m.mode() & 0o077 != 0 {
                    bad.push(n.clone());
                }
                present.push(n.clone());
            }
            _ => missing.push(n.clone()),
        }
    }
    let v = json!({"id": id, "declared": spec.exec.secrets, "present": present, "missing": missing, "bad_mode": bad, "store": dir});
    if json_out {
        print_json(&v, true);
    } else {
        print_secret_check(id, &v);
    }
    if !missing.is_empty() || !bad.is_empty() {
        return Err(CtlError::failed(
            format!("{id}: {} missing, {} with loose permissions in {}", missing.len(), bad.len(), dir.display()),
            "copy them with `service-manager import-ams --copy-secrets` or set them with `secret set`; chmod 600 the files",
        ));
    }
    Ok(())
}

fn metrics(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["since", "until", "step", "agg", "service"], &["catalog"])?;
    let hub = Hub::connect(&a)?;
    if a.flag("catalog") {
        let [node] = a.pos.as_slice() else {
            return Err(CtlError::Usage("metrics <node> --catalog".into()));
        };
        let v = hub.get("/v1/metrics/catalog", &[("node", node.clone())])?;
        print_json(&v, a.json());
        return Ok(());
    }
    let [node, series] = a.pos.as_slice() else {
        return Err(CtlError::Usage("metrics <node> <series> [--since 6h] [--step 5m]; list series with `metrics <node> --catalog`".into()));
    };
    let since = a.val("since").unwrap_or("1h");
    let from = if since.starts_with('-') { since.to_string() } else if super::parse_duration_s(since).is_some() { format!("-{since}") } else { since.to_string() };
    let mut q = vec![("node", node.clone()), ("metric", series.clone()), ("from", from)];
    for k in ["until", "step", "agg", "service"] {
        if let Some(v) = a.val(k) {
            q.push((if k == "until" { "to" } else { k }, v.to_string()));
        }
    }
    let v = hub.get("/v1/metrics/query", &q)?;
    if a.json() {
        print_json(&v, true);
        return Ok(());
    }
    let pts = items(&v, &["points", "values", "data"]);
    if pts.is_empty() {
        print_json(&v, false);
        return Ok(());
    }
    let mut t = Table::new(&["time", "value"]);
    for pt in pts {
        let (ts, val) = match &pt {
            Value::Array(x) if x.len() >= 2 => (x[0].clone(), x[1].clone()),
            o => (o.get("ts_ms").or_else(|| o.get("ts")).cloned().unwrap_or(Value::Null), o.get("value").or_else(|| o.get("v")).cloned().unwrap_or(Value::Null)),
        };
        let ts_s = ts.as_i64().map(crate::util::rfc3339).unwrap_or_else(|| ts.to_string());
        // null = no data for that step (not zero).
        t.row(vec![ts_s, if val.is_null() { "null".into() } else { val.to_string() }]);
    }
    t.print();
    Ok(())
}

fn processes(p: &mut lexopt::Parser) -> Result<(), CtlError> {
    let a = parse_args(p, &["sort", "limit"], &[])?;
    let [node] = a.pos.as_slice() else {
        return Err(CtlError::Usage("processes <node> [--sort cpu|memory] [--limit N]".into()));
    };
    let q = vec![("sort", a.val("sort").unwrap_or("memory").to_string()), ("limit", a.val("limit").unwrap_or("20").to_string())];
    let v = Hub::connect(&a)?.get(&format!("/v1/nodes/{node}/processes"), &q)?;
    if a.json() {
        print_json(&v, true);
        return Ok(());
    }
    let mut t = Table::new(&["pid", "cpu", "memory", "user", "name", "service"]);
    for x in items(&v, &["processes", "items"]) {
        t.row(vec![field(&x, &["pid"]), field(&x, &["cpu", "cpu_pct"]), field(&x, &["memory_bytes", "rss", "footprint"]), field(&x, &["user"]), field(&x, &["name", "comm"]), field(&x, &["service"])]);
    }
    if t.is_empty() {
        print_json(&v, false);
    } else {
        t.print();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_normalize() {
        assert_eq!(normalize_secret(b"abc\n".to_vec()).unwrap(), b"abc");
        assert_eq!(normalize_secret(b"abc\r\n".to_vec()).unwrap(), b"abc");
        assert_eq!(normalize_secret(b"a\n\n".to_vec()).unwrap(), b"a\n");
        assert!(normalize_secret(b"\n".to_vec()).is_err());
        assert!(normalize_secret(b"a\0b".to_vec()).is_err());
    }

    #[test]
    fn decls_from_dir() {
        let dir = std::env::temp_dir().join(format!("sm-decls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("services")).unwrap();
        std::fs::create_dir_all(dir.join("nodes")).unwrap();
        std::fs::write(dir.join("services/a.toml"), "id = \"a\"\nnode = \"mini\"\nruntime = \"launchd\"\n[exec]\nargv = [\"/bin/sleep\", \"1\"]\n").unwrap();
        std::fs::write(dir.join("nodes/mini.json"), r#"{"node":"mini","sources":[]}"#).unwrap();
        std::fs::write(dir.join("README.md"), "ignored").unwrap();
        let d = load_decls(&dir).unwrap();
        assert_eq!((d.services.len(), d.nodes.len()), (1, 1));
        std::fs::write(dir.join("services/b.toml"), "id = \"B\"\nnode = \"mini\"\nruntime = \"launchd\"\n[exec]\nargv = [\"x\"]\n").unwrap();
        assert!(load_decls(&dir).unwrap_err().contains("must match"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
