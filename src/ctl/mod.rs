//! CLI commands that talk to the hub (status, services, events --follow, logs, apply, secret, ...).
//!
//! Every command takes `--json` (machine output on stdout, stable field names) and `--hub URL`.
//! Exit codes: 0 ok, 1 operation failed, 2 usage or configuration error, 3 hub unreachable.
//! Errors always end with what to do next; with `--json` they are printed on stdout as
//! `{"ok":false,"error":{"kind","message","hint","status"}}` so an AI operator parses one stream.
//!
//! Hub endpoints used (architecture §10.3/§10.4, hub-core's router):
//!   GET  /v1/state, /v1/nodes, /v1/services[?node=], /v1/alerts, /v1/silences, /v1/specs
//!   GET  /v1/events?after=&type=&node=&service=&min_severity=&limit=&wait=   (410 = cursor expired)
//!   GET  /v1/metrics/query?node=&metric=&from=&step=, /v1/metrics/catalog?node=
//!   GET  /v1/nodes/<node>/processes?sort=&limit=, /v1/secrets/<id>
//!   POST /v1/services/<id>/{start,stop,restart,logs}, /v1/alerts/<fp>/ack, /v1/silences,
//!        /v1/apply[?dry_run=1], /v1/secrets/<id>/<NAME>
//!   DELETE /v1/services/<id>, /v1/silences/<id>
//! Writes carry `Idempotency-Key`; auth is `Authorization: Bearer <token>`.

pub mod commands;
pub mod config;
pub mod doctor;
pub mod events;
pub mod http;
pub mod table;

use std::collections::{BTreeMap, BTreeSet};

use lexopt::prelude::*;
use serde_json::{json, Value};

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_UNREACHABLE: i32 = 3;

#[derive(Debug)]
pub enum CtlError {
    Usage(String),
    Unreachable { msg: String, hint: String },
    Failed { msg: String, hint: String, status: Option<u16> },
}

impl CtlError {
    pub fn failed(msg: impl Into<String>, hint: impl Into<String>) -> CtlError {
        CtlError::Failed { msg: msg.into(), hint: hint.into(), status: None }
    }
    pub fn code(&self) -> i32 {
        match self {
            CtlError::Usage(_) => EXIT_USAGE,
            CtlError::Unreachable { .. } => EXIT_UNREACHABLE,
            CtlError::Failed { .. } => EXIT_FAILED,
        }
    }
    pub fn print(&self, json_out: bool) {
        let (kind, msg, hint, status) = match self {
            CtlError::Usage(m) => ("usage", m.as_str(), "run `service-manager help`", None),
            CtlError::Unreachable { msg, hint } => ("unreachable", msg.as_str(), hint.as_str(), None),
            CtlError::Failed { msg, hint, status } => ("failed", msg.as_str(), hint.as_str(), *status),
        };
        if json_out {
            println!(
                "{}",
                json!({"ok": false, "error": {"kind": kind, "message": msg, "hint": hint, "status": status, "exit_code": self.code()}})
            );
        } else {
            eprintln!("service-manager: {msg}");
            if !hint.is_empty() {
                eprintln!("  next: {hint}");
            }
        }
    }
}

impl From<String> for CtlError {
    fn from(s: String) -> Self {
        CtlError::Usage(s)
    }
}

/// Parsed arguments of one command: positionals, valued options, boolean flags.
#[derive(Debug, Default)]
pub struct Args {
    pub pos: Vec<String>,
    vals: BTreeMap<String, Vec<String>>,
    flags: BTreeSet<String>,
}

impl Args {
    pub fn val(&self, name: &str) -> Option<&str> {
        self.vals.get(name).and_then(|v| v.last()).map(String::as_str)
    }
    pub fn vals(&self, name: &str) -> Vec<String> {
        self.vals.get(name).cloned().unwrap_or_default()
    }
    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }
    pub fn num<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, CtlError> {
        match self.val(name) {
            None => Ok(None),
            Some(v) => v.parse().map(Some).map_err(|_| CtlError::Usage(format!("--{name}: expected a number, got {v:?}"))),
        }
    }
    pub fn json(&self) -> bool {
        self.flag("json")
    }
}

/// Options are given as `"long"` or `"long|s"` (short alias). `--hub`, `--timeout` and `--json`
/// are added to every command.
pub fn parse_args(p: &mut lexopt::Parser, valued: &[&str], bools: &[&str]) -> Result<Args, CtlError> {
    let split = |spec: &str| -> (String, Option<char>) {
        match spec.split_once('|') {
            Some((l, s)) => (l.to_string(), s.chars().next()),
            None => (spec.to_string(), None),
        }
    };
    let mut valued: Vec<(String, Option<char>)> = valued.iter().map(|s| split(s)).collect();
    let mut bools: Vec<(String, Option<char>)> = bools.iter().map(|s| split(s)).collect();
    valued.push(("hub".into(), None));
    valued.push(("timeout".into(), None));
    bools.push(("json".into(), None));
    let mut a = Args::default();
    let err = |e: lexopt::Error| CtlError::Usage(e.to_string());
    while let Some(arg) = p.next().map_err(err)? {
        let name = match &arg {
            Long(l) => {
                if let Some((n, _)) = valued.iter().find(|(n, _)| n == l) {
                    Some((n.clone(), true))
                } else {
                    bools.iter().find(|(n, _)| n == l).map(|(n, _)| (n.clone(), false))
                }
            }
            Short(c) => {
                if let Some((n, _)) = valued.iter().find(|(_, s)| *s == Some(*c)) {
                    Some((n.clone(), true))
                } else {
                    bools.iter().find(|(_, s)| *s == Some(*c)).map(|(n, _)| (n.clone(), false))
                }
            }
            Value(v) => {
                a.pos.push(v.clone().string().map_err(|_| CtlError::Usage("argument is not UTF-8".into()))?);
                continue;
            }
        };
        match name {
            Some((n, true)) => {
                let v = p.value().map_err(err)?.string().map_err(|_| CtlError::Usage(format!("--{n}: value is not UTF-8")))?;
                a.vals.entry(n).or_default().push(v);
            }
            Some((n, false)) => {
                a.flags.insert(n);
            }
            None => return Err(CtlError::Usage(arg.unexpected().to_string())),
        }
    }
    Ok(a)
}

pub fn main(cmd: &str, p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    // `--json` may appear anywhere; remember it for error output even when parsing fails.
    let json_hint = std::env::args().any(|a| a == "--json");
    let r = commands::run(cmd, p);
    Ok(match r {
        Ok(()) => EXIT_OK,
        Err(e) => {
            e.print(json_hint);
            e.code()
        }
    })
}

/// Prints a JSON value: compact for `--json`, pretty otherwise.
pub fn print_json(v: &Value, compact: bool) {
    if compact {
        println!("{v}");
    } else {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    }
}

/// First present field among `keys`, rendered for a table cell ("-" when absent).
pub fn field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let mut cur = v;
        let mut ok = true;
        for part in k.split('.') {
            match cur.get(part) {
                Some(x) => cur = x,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !cur.is_null() {
            return match cur {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                other => other.to_string(),
            };
        }
    }
    "-".into()
}

/// The list in a response: a bare array, or the first array under one of `keys`.
pub fn items(v: &Value, keys: &[&str]) -> Vec<Value> {
    if let Some(a) = v.as_array() {
        return a.clone();
    }
    for k in keys {
        if let Some(a) = v.get(*k).and_then(Value::as_array) {
            return a.clone();
        }
    }
    Vec::new()
}

/// Durations like `90s`, `30m`, `6h`, `7d` (a bare number is seconds).
pub fn parse_duration_s(s: &str) -> Option<i64> {
    let s = s.trim().trim_start_matches('-');
    let (num, mult) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1),
        'm' => (&s[..s.len() - 1], 60),
        'h' => (&s[..s.len() - 1], 3600),
        'd' => (&s[..s.len() - 1], 86_400),
        'w' => (&s[..s.len() - 1], 7 * 86_400),
        c if c.is_ascii_digit() => (s, 1),
        _ => return None,
    };
    num.parse::<i64>().ok().filter(|n| *n >= 0).map(|n| n * mult)
}

/// `--since` value → Unix ms: a duration ago (`30m`), an RFC 3339 UTC time, or Unix ms.
pub fn parse_since_ms(s: &str) -> Option<i64> {
    if let Some(ms) = crate::model::event::parse_rfc3339_ms(s) {
        return Some(ms);
    }
    if s.len() >= 12 && s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().ok();
    }
    parse_duration_s(s).map(|d| crate::util::now_ms() - d * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_s("30m"), Some(1800));
        assert_eq!(parse_duration_s("-6h"), Some(21_600));
        assert_eq!(parse_duration_s("45"), Some(45));
        assert_eq!(parse_duration_s("2d"), Some(172_800));
        assert_eq!(parse_duration_s("x"), None);
        assert_eq!(parse_since_ms("2026-12-13T02:31:07Z"), Some(1_797_129_067_000));
        let now = crate::util::now_ms();
        let ago = parse_since_ms("1h").unwrap();
        assert!((now - 3_600_000 - ago).abs() < 5_000);
    }

    #[test]
    fn field_lookup() {
        let v = json!({"a": {"b": 3}, "s": "x", "n": null});
        assert_eq!(field(&v, &["n", "a.b"]), "3");
        assert_eq!(field(&v, &["s"]), "x");
        assert_eq!(field(&v, &["zz"]), "-");
        assert_eq!(items(&json!({"nodes": [1, 2]}), &["nodes"]).len(), 2);
        assert_eq!(items(&json!([1]), &[]).len(), 1);
    }

    #[test]
    fn args() {
        let mut p = lexopt::Parser::from_args(["x", "--tail", "5", "-f", "--json", "--hub", "http://h:1"]);
        let a = parse_args(&mut p, &["tail"], &["follow|f"]).unwrap();
        assert_eq!(a.pos, vec!["x"]);
        assert_eq!(a.val("tail"), Some("5"));
        assert!(a.flag("follow") && a.json());
        assert_eq!(a.val("hub"), Some("http://h:1"));
        let mut p = lexopt::Parser::from_args(["--nope"]);
        assert!(matches!(parse_args(&mut p, &[], &[]), Err(CtlError::Usage(_))));
    }
}
