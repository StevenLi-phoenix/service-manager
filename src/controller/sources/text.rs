//! Log line classification, cause signatures and redaction, ported from AMS (commit ec9baac).
//!
//! | AMS (Python)                                   | here                          |
//! |------------------------------------------------|-------------------------------|
//! | `ams.events.classify` / `_heuristic` / `_from_level_prefix` / `_from_json` | [`classify`] |
//! | `ams.ops.observe.logs.classify` (`_STATED`)    | [`classify_stated`] (a stated level wins in every format; AMS honoured it only in `auto`/`level-prefix`) |
//! | `ams.ops.observe.logs.noteworthy`              | [`noteworthy`]                |
//! | `ams.ops.text.signature` / `_json_signature` / `_ID_RULES` | [`signature`]     |
//! | `ams.platform.policy.normalize_cause_text` / `cause_key` | [`normalize_cause_text`] |
//! | `ams.ops.text.redact` / `strip_controls` / `clip` / `sanitize` | same names     |
//!
//! Python's `re` lookarounds have no equivalent in the `regex` crate; each one is emulated with a
//! capture plus a check in [`replace_checked`], which restarts the search one character later on a
//! rejected match exactly like a failed lookaround does. `testdata/parity.json` (generated from the
//! Python by `testdata/gen_parity.py`) pins every rule.

use std::sync::LazyLock;

use regex::{Captures, Regex};

/// Line severity, same order and numbers as `ams.events.Severity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LineSeverity {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl LineSeverity {
    pub fn name(self) -> &'static str {
        match self {
            LineSeverity::Debug => "DEBUG",
            LineSeverity::Info => "INFO",
            LineSeverity::Warning => "WARNING",
            LineSeverity::Error => "ERROR",
            LineSeverity::Critical => "CRITICAL",
        }
    }
    pub fn to_event(self) -> crate::model::event::Severity {
        use crate::model::event::Severity as S;
        match self {
            LineSeverity::Debug => S::Debug,
            LineSeverity::Info => S::Info,
            LineSeverity::Warning => S::Warning,
            LineSeverity::Error => S::Error,
            LineSeverity::Critical => S::Critical,
        }
    }
}

/// `[logging] format` of a declaration. Unknown strings behave like `auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Auto,
    LevelPrefix,
    Json,
    Plain,
}

impl LogFormat {
    pub fn parse(s: &str) -> LogFormat {
        match s {
            "plain" => LogFormat::Plain,
            "json" => LogFormat::Json,
            "level-prefix" => LogFormat::LevelPrefix,
            _ => LogFormat::Auto,
        }
    }
}

/// `ams.events.MAX_LINE_BYTES`.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// `ams.platform.policy.MAX_CAUSE_TEXT` (characters).
const MAX_CAUSE_TEXT: usize = 240;

fn re(p: &str) -> Regex {
    // Patterns are compile-time constants covered by tests; a failure here is a programming bug.
    Regex::new(p).unwrap_or_else(|e| panic!("bad built-in regex {p:?}: {e}"))
}

macro_rules! lazy_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

// ---- ams.events ------------------------------------------------------------------------------
static SEVERITY_PATTERNS: LazyLock<Vec<(Regex, LineSeverity)>> = LazyLock::new(|| {
    vec![
        (re(r"(?i)\b(CRITICAL|FATAL|PANIC|EMERG)\b"), LineSeverity::Critical),
        (re(r"^Traceback \(most recent call last\)"), LineSeverity::Error),
        (re(r"(?i)\b(ERROR|ERR|EXCEPTION|SEGFAULT|SEGMENTATION FAULT)\b"), LineSeverity::Error),
        (re(r"^\s*\w*(Error|Exception)\b:"), LineSeverity::Error),
        (re(r"(?i)\b(WARNING|WARN|DEPRECAT\w*)\b"), LineSeverity::Warning),
        (re(r"(?i)\b(DEBUG|TRACE)\b"), LineSeverity::Debug),
    ]
});
lazy_re!(NOISE, r"^\(Use `node --trace-[a-z-]+ \.\.\.` to show where the \w+ was created\)$");
lazy_re!(
    LEVEL_PREFIX,
    r"^(?P<level>[A-Za-z]+)[ \t]+(?:\[(?P<tag>[a-z0-9][a-z0-9_-]*)\][ \t]+)?(?P<name>[^\s:]+):"
);
lazy_re!(JSON_START, r"^\s*\{");

fn level_name(s: &str) -> Option<LineSeverity> {
    Some(match s.to_uppercase().as_str() {
        "DEBUG" | "TRACE" => LineSeverity::Debug,
        "INFO" | "NOTICE" => LineSeverity::Info,
        "WARN" | "WARNING" => LineSeverity::Warning,
        "ERROR" | "ERR" => LineSeverity::Error,
        "CRITICAL" | "FATAL" | "PANIC" => LineSeverity::Critical,
        _ => return None,
    })
}

fn heuristic(text: &str) -> LineSeverity {
    if NOISE.is_match(text) {
        return LineSeverity::Info;
    }
    for (p, sev) in SEVERITY_PATTERNS.iter() {
        if p.is_match(text) {
            return *sev;
        }
    }
    LineSeverity::Info
}

fn from_level_prefix(text: &str) -> Option<LineSeverity> {
    let c = LEVEL_PREFIX.captures(text)?;
    level_name(c.name("level")?.as_str())
}

/// Pool member tag of a `LEVEL [<member>] <logger>: ...` line (`ams.events.member_tag`).
pub fn member_tag(text: &str) -> Option<&str> {
    LEVEL_PREFIX.captures(text)?.name("tag").map(|m| m.as_str())
}

fn parse_json_object(text: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn from_json(text: &str) -> Option<LineSeverity> {
    if !JSON_START.is_match(text) {
        return None;
    }
    let obj = parse_json_object(text)?;
    for key in ["level", "severity"] {
        if let Some(serde_json::Value::String(v)) = obj.get(key)
            && let Some(sev) = level_name(py_strip(v))
        {
            return Some(sev);
        }
    }
    None
}

/// `ams.events.classify`: severity of one line given the declared format.
pub fn classify(text: &str, fmt: LogFormat) -> LineSeverity {
    if matches!(fmt, LogFormat::Auto | LogFormat::LevelPrefix)
        && let Some(s) = from_level_prefix(text)
    {
        return s;
    }
    if matches!(fmt, LogFormat::Auto | LogFormat::Json)
        && let Some(s) = from_json(text)
    {
        return s;
    }
    heuristic(text)
}

// ---- ams.ops.observe.logs --------------------------------------------------------------------
// Python: `...\]?(?=\s|:)`; the lookahead is consumed here, which matches the same lines and
// captures the same level (leftmost-first alternation order is kept). The numeric UTC offset
// (`+00:00`, `-0500`) is an addition to the Python pattern.
lazy_re!(
    STATED,
    r"^\d{4}-\d{2}-\d{2}[ T][\d:,.]+(?:Z|[+-]\d{2}:?\d{2})?\s+\[?(DEBUG|INFO|WARNING|WARN|ERROR|CRITICAL|FATAL)\]?(?:\s|:)"
);

/// The level a line states about itself in a form that free text does not produce by accident:
/// `<timestamp> LEVEL ...` or a JSON object with a string `level` / `severity`.
fn stated_level(line: &str) -> Option<LineSeverity> {
    STATED.captures(line).and_then(|c| level_name(c.get(1)?.as_str())).or_else(|| from_json(line))
}

/// Severity of one service log line. A level the line states ([`stated_level`]) wins whatever the
/// declared format is, so an INFO line whose payload mentions "Error" stays INFO; only lines that
/// state none (tracebacks, bare prints) go to [`classify`] and its keyword heuristic. The format
/// therefore only decides whether a bare `LEVEL logger:` prefix counts as a stated level.
///
/// Differs from `ams.ops.observe.logs.classify`, which ignored stated levels under `plain` (the
/// default format) and `json`.
pub fn classify_stated(line: &str, fmt: LogFormat) -> LineSeverity {
    let text = clip_bytes(line, MAX_LINE_BYTES).trim_end_matches(['\r', '\n']);
    stated_level(text).unwrap_or_else(|| classify(text, fmt))
}

/// `ams.ops.observe.logs.noteworthy` for one line: WARNING or worse.
pub fn noteworthy(line: &str, fmt: LogFormat) -> Option<LineSeverity> {
    let s = classify_stated(line, fmt);
    (s >= LineSeverity::Warning).then_some(s)
}

// ---- ams.platform.policy normalization --------------------------------------------------------
static NORM_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (re(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?"), "<ts>"),
        (re(r"\[\d{1,2}/[A-Za-z]{3}/\d{4}[ :]\d{2}:\d{2}:\d{2}[^\]]*\]"), "<ts>"),
        (re(r"\b\d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?\b"), "<ts>"),
        (re(r"\b1[0-9]{9}\.[0-9]+\b"), "<ts>"),
        (re(r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?"), "<addr>"),
        (re(r"\b[Pp][Ii][Dd]\s*[=: ]\s*\d+"), "pid=<n>"),
        (re(r"\b[0-9a-fA-F]{32,64}\b"), "<hex>"),
    ]
});
// Python: `\b(?=[0-9a-fA-F]*[a-fA-F])[0-9a-fA-F]{7,}\b` -- the letter requirement is checked on
// the match (a hex run can only match whole, so the lookahead sees exactly the matched text).
lazy_re!(SHORT_HEX, r"\b[0-9a-fA-F]{7,}\b");
lazy_re!(LONG_NUM, r"\b\d{3,}\b");
lazy_re!(WS, r"\s+");

/// Replaces matches of `re` in `text`; `f` returning None rejects a match, and the search resumes
/// one character after its start (what a failing lookaround does in a backtracking engine).
fn replace_checked(re: &Regex, text: &str, f: impl Fn(&Captures) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0; // bytes of `text` already copied to `out`
    let mut pos = 0;
    while pos <= text.len() {
        let Some(c) = re.captures_at(text, pos) else { break };
        let Some(m) = c.get(0) else { break };
        match f(&c) {
            Some(rep) => {
                out.push_str(&text[copied..m.start()]);
                out.push_str(&rep);
                copied = m.end();
                pos = if m.end() == m.start() { next_char(text, m.end()) } else { m.end() };
            }
            None => pos = next_char(text, m.start()),
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn next_char(text: &str, i: usize) -> usize {
    text.get(i..).and_then(|s| s.chars().next()).map(|c| i + c.len_utf8()).unwrap_or(text.len() + 1)
}

/// `ams.platform.policy.normalize_cause_text`.
pub fn normalize_cause_text(text: &str) -> String {
    let mut out = text.to_string();
    for (p, rep) in NORM_RULES.iter() {
        out = p.replace_all(&out, regex::NoExpand(rep)).into_owned();
    }
    out = replace_checked(&SHORT_HEX, &out, |c| {
        c.get(0).filter(|m| m.as_str().bytes().any(|b| b.is_ascii_alphabetic())).map(|_| "<hex>".into())
    });
    out = LONG_NUM.replace_all(&out, "<n>").into_owned();
    let out = WS.replace_all(&out, " ");
    take_chars(py_strip(&out), MAX_CAUSE_TEXT).to_string()
}

/// `ams.platform.policy.cause_key`.
pub fn cause_key(service: &str, kind: &str, text: &str) -> String {
    let service = if service.is_empty() { "-" } else { service };
    format!("{service}|{kind}|{}", normalize_cause_text(text))
}

// ---- ams.ops.text ----------------------------------------------------------------------------
lazy_re!(YT_CHANNEL, r"\bUC[\w-]{22}\b");
// Python: `(?<=\[youtube\] )[\w-]{11}(?=:)`
lazy_re!(YT_BRACKET, r"\[youtube\] ([\w-]{11}):");
// Python: `(?<=\bv=)[\w-]{11}\b`
lazy_re!(YT_V, r"\bv=([\w-]{11})\b");
lazy_re!(YT_CHANNEL_SHORT, r"\bUC\w{3,}\b");
lazy_re!(RETRY, r"(?i)\b(attempts?|after|retrying in)\s+\d+(?:/\d+)?(?:\.\d+)?");
lazy_re!(DIGITS, r"\d+");

fn json_signature(service: &str, text: &str) -> Option<String> {
    if !py_lstrip(text).starts_with('{') {
        return None;
    }
    let obj = parse_json_object(text)?;
    let serde_json::Value::String(msg) = obj.get("msg")? else { return None };
    let where_ = ["src", "source", "component"]
        .iter()
        .find_map(|k| obj.get(*k).filter(|v| py_truthy(v)).map(py_str))
        .unwrap_or_default();
    let level = obj.get("level").map(py_str).unwrap_or_default();
    let msg = DIGITS.replace_all(msg, "N");
    let s = format!("{service}|json|{level}|{msg}|{where_}");
    Some(take_chars(&s, 300).to_string())
}

/// `ams.ops.text.signature`: stable identity of a log line's cause.
pub fn signature(service: &str, text: &str) -> String {
    if let Some(s) = json_signature(service, text) {
        return s;
    }
    let mut pre = YT_CHANNEL.replace_all(text, "<yt-channel>").into_owned();
    pre = YT_BRACKET.replace_all(&pre, "[youtube] <yt-id>:").into_owned();
    pre = YT_V.replace_all(&pre, "v=<yt-id>").into_owned();
    pre = YT_CHANNEL_SHORT.replace_all(&pre, "<yt-channel>").into_owned();
    pre = RETRY.replace_all(&pre, "${1} N").into_owned();
    cause_key(service, "log", &pre)
}

static SECRET_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (re(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}"), "${1} <redacted>"),
        (re(r"\b(?:llmgw|pat|sk|ghp|gho|ghs|github_pat|xox[abp])[_-][A-Za-z0-9_-]{8,}"), "<redacted>"),
        (re(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"), "<redacted-jwt>"),
    ]
});
// Python: `...(\s*[=:]\s*)(?!<redacted)[^\s&;,\"'}]{4,}`
lazy_re!(
    SECRET_KV,
    r#"(?i)\b(token|key|secret|password|passwd|sessdata|bili_jct|sid|psid|psidts|auth|authorization|cookie|api[_-]?key)(\s*[=:]\s*)([^\s&;,"'}]{4,})"#
);
lazy_re!(SECRET_HEX, r"\b[0-9a-fA-F]{32,}\b");
lazy_re!(CONTROL, r"[\x00-\x08\x0b-\x1f\x7f-\u{9f}]");
lazy_re!(TAB_NL, r"[\t\n]+");

/// `ams.ops.text.redact`.
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for (p, rep) in SECRET_RULES.iter() {
        out = p.replace_all(&out, *rep).into_owned();
    }
    out = replace_checked(&SECRET_KV, &out, |c| {
        let v = c.get(3)?.as_str();
        if v.starts_with("<redacted") {
            return None;
        }
        Some(format!("{}{}<redacted>", c.get(1)?.as_str(), c.get(2)?.as_str()))
    });
    SECRET_HEX.replace_all(&out, "<redacted-hex>").into_owned()
}

/// `ams.ops.text.strip_controls`.
pub fn strip_controls(text: &str) -> String {
    let t = TAB_NL.replace_all(text, " ");
    CONTROL.replace_all(&t, "").into_owned()
}

/// `ams.ops.text.clip` (characters, not bytes).
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut s = take_chars(text, limit.saturating_sub(1)).to_string();
    s.push('…');
    s
}

/// `ams.ops.text.sanitize`: no controls, no secrets, at most `limit` characters.
pub fn sanitize(text: &str, limit: usize) -> String {
    clip(&redact(&strip_controls(text)), limit)
}

// ---- Python string helpers ---------------------------------------------------------------------
fn take_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}
fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}
fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(py_space)
}

pub(crate) fn py_truthy(v: &serde_json::Value) -> bool {
    use serde_json::Value as V;
    match v {
        V::Null => false,
        V::Bool(b) => *b,
        V::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        V::String(s) => !s.is_empty(),
        V::Array(a) => !a.is_empty(),
        V::Object(o) => !o.is_empty(),
    }
}

/// Python `str()` of a decoded JSON value (close enough for the cause key; repr of containers is
/// approximated).
pub(crate) fn py_str(v: &serde_json::Value) -> String {
    use serde_json::Value as V;
    match v {
        V::Null => "None".into(),
        V::Bool(true) => "True".into(),
        V::Bool(false) => "False".into(),
        V::String(s) => s.clone(),
        V::Number(n) => n.to_string(),
        V::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        V::Object(o) => format!(
            "{{{}}}",
            o.iter().map(|(k, v)| format!("'{k}': {}", py_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn py_repr(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => format!("'{s}'"),
        other => py_str(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn parity() -> Value {
        serde_json::from_str(include_str!("testdata/parity.json")).unwrap()
    }

    fn sev_num(s: LineSeverity) -> i64 {
        s as i64
    }

    const FORMATS: [(&str, LogFormat); 4] = [
        ("auto", LogFormat::Auto),
        ("plain", LogFormat::Plain),
        ("json", LogFormat::Json),
        ("level-prefix", LogFormat::LevelPrefix),
    ];

    #[test]
    fn classify_matches_ams_events() {
        let p = parity();
        let mut n = 0;
        for case in p["classify"].as_array().unwrap() {
            let line = case["line"].as_str().unwrap();
            for (name, fmt) in FORMATS {
                let want = case["sev"][name].as_i64().unwrap();
                assert_eq!(sev_num(classify(line, fmt)), want, "classify({line:?}, {name})");
                n += 1;
            }
        }
        assert!(n > 400);
    }

    /// Same as AMS except where the line states its level: that level wins in every format, not
    /// only in the formats AMS looked for it in.
    #[test]
    fn stated_classify_matches_ams_ops_logs() {
        let p = parity();
        let mut differ = vec![];
        for case in p["ops_classify"].as_array().unwrap() {
            let line = case["line"].as_str().unwrap();
            for (name, fmt) in FORMATS {
                let (got, want) = (classify_stated(line, fmt), case["sev"][name].as_i64().unwrap());
                if sev_num(got) != want {
                    assert_eq!(Some(got), stated_level(line), "ops classify({line:?}, {name})");
                    assert_eq!(sev_num(got), case["sev"]["auto"].as_i64().unwrap(), "ops classify({line:?}, {name})");
                    differ.push((name, line));
                }
            }
        }
        let info_json = r#"{"level":"info","msg":"ERROR: connection refused"}"#;
        let info_text = "2026-10-31 03:38:11 INFO request ERROR in body";
        assert_eq!(differ, [("plain", info_json), ("level-prefix", info_json), ("plain", info_text), ("json", info_text)]);
    }

    /// Lines from mini's logs: a stated level wins over keywords in the payload.
    #[test]
    fn stated_level_wins_in_every_format() {
        use LineSeverity::*;
        let cases = [
            // factorio-bridge (declared `plain`): a tool that answered with an error is an INFO line.
            (
                r#"2026-12-21 12:27:35,318 INFO factorio_mcp.multi {"evt": "tool", "tool": "job_status", "ok": false, "error": "Error executing tool job_status: unknown job #8438 (finished jobs are forgotten after 5 minutes)"}"#,
                Info,
            ),
            (r#"2026-12-21 09:58:40,781 WARNING factorio_mcp.hub {"evt": "hub.closed", "error": "ConnectionClosedError: no close frame received or sent"}"#, Warning),
            ("2026-12-21 17:58:08,319 ERROR factorio_mcp.hub token file is missing", Error),
            ("2026-12-21 17:58:08,319 CRITICAL factorio_mcp.hub giving up", Critical),
            // the launcher's own line, in the stderr of every launchd service
            ("2026-12-21T23:04:05.798Z INFO launch: demo: pid 29120 exited with an error status", Info),
            ("2026-12-21T17:58:08-05:00 INFO demo: last error cleared", Info),
            ("2026-12-21T17:58:08.319+0000 ERROR demo: boom", Error),
            // bili-svc, openwrt-dsh-watch (declared `json`)
            (r#"{"ts": "2026-12-21T17:18:31-0500", "level": "error", "logger": "bili_svc.http", "msg": "unhandled error"}"#, Error),
            (r#"{"ts":"2026-12-21T21:22:45Z","level":"info","event":"ok","detail":"no error, 0 failures"}"#, Info),
            (r#"{"level":"warn","msg":"fatal: not a git repository"}"#, Warning),
        ];
        for (line, want) in cases {
            for (name, fmt) in FORMATS {
                assert_eq!(classify_stated(line, fmt), want, "{name}: {line}");
            }
        }
    }

    /// Lines that state no level still go through the keyword heuristic, whatever the format.
    #[test]
    fn unstated_lines_keep_the_keyword_heuristic() {
        let errors = [
            "Traceback (most recent call last):",
            "ConnectionResetError: [Errno 54] Connection reset by peer",
            "24733.362 Error MainLoop.cpp:1509: Exception at tick 6899509: Sendto failed (49: Can't assign requested address)",
            "INFO - [G] ERROR LOADING GAME: Card area 'shop_jokers' not instantiated before load",
            r#"{"event":"render","msg":"ERROR without a level field"}"#,
            r#"{"level":30,"msg":"numeric level, ERROR in the text"}"#,
            r#"{"level":"info","msg":"cut off mid-line, ERROR"#,
            "2026-12-21 17:58:08 ERROR",
        ];
        for line in errors {
            for (name, fmt) in FORMATS {
                assert_eq!(classify_stated(line, fmt), LineSeverity::Error, "{name}: {line}");
            }
        }
        assert_eq!(classify_stated("362960.850 Info RemoteCommandProcessor.cpp:236: New RCON connection", LogFormat::Plain), LineSeverity::Info);
        assert_eq!(classify_stated("2026-12-17 14:31:02Z: Job test completed with result: Failed", LogFormat::Plain), LineSeverity::Info);
    }

    #[test]
    fn signature_matches_ams_text() {
        let p = parity();
        for case in p["signature"].as_array().unwrap() {
            let (svc, line) = (case["service"].as_str().unwrap(), case["line"].as_str().unwrap());
            assert_eq!(signature(svc, line), case["sig"].as_str().unwrap(), "signature({svc:?}, {line:?})");
        }
    }

    #[test]
    fn redact_and_sanitize_match_ams_text() {
        let p = parity();
        for case in p["sanitize"].as_array().unwrap() {
            let line = case["line"].as_str().unwrap();
            assert_eq!(redact(line), case["redact"].as_str().unwrap(), "redact({line:?})");
            assert_eq!(sanitize(line, 160), case["sanitize"].as_str().unwrap(), "sanitize({line:?})");
        }
    }

    // The AMS unit tests, verbatim (tests/test_events.py, tests/ops/test_ops_text.py).
    #[test]
    fn ams_unit_cases() {
        use LineSeverity::*;
        assert_eq!(classify("2024 INFO started", LogFormat::Auto), Info);
        assert_eq!(classify("warn: low disk", LogFormat::Auto), Warning);
        assert_eq!(classify("ValueError: bad thing", LogFormat::Auto), Error);
        assert_eq!(classify("error then fatal", LogFormat::Auto), Critical);
        assert_eq!(classify(r#"{"level":"info","msg":"ERROR: nope"}"#, LogFormat::Plain), Error);
        assert_eq!(member_tag("INFO [kvservice] kvservice.main: started"), Some("kvservice"));
        assert_eq!(strip_controls("a\x1b[31mb\tc\nd\x07"), "a[31mb c d");
        assert_eq!(clip("xxxxxxxxxx", 5), "xxxx…");
        assert_eq!(sanitize("ok \x1b token=zzzzzzzz", 100), "ok  token=<redacted>");
        let s = "watch: feed fetch HTTP Error 404: Not Found (attempt 1/4), retrying in 0.3s";
        assert_eq!(redact(s), s);
        let a = "2026-10-30 23:48:08,615 WARNING watch: RSS feed for UCQSEAbOs6vsJfy7WN7iYaGQ failed after 4 attempts";
        let b = "2026-10-31 01:02:03,111 WARNING watch: RSS feed for UCpWFwhNVukgTRJGNVOIrfTg failed after 3 attempts";
        assert_eq!(signature("kaorou-daemon", a), signature("kaorou-daemon", b));
        assert_ne!(signature("kaorou-daemon", a), signature("kaorou-api", a));
    }

    #[test]
    fn lookaround_emulation_resumes_inside_rejected_match() {
        // Python finds `key=abcd` after rejecting `token=<redacted>key=abcd` at "token".
        assert_eq!(redact("token=<redacted>key=abcd"), "token=<redacted>key=<redacted>");
        assert_eq!(normalize_cause_text("id 1234567 and abcdef12"), "id <n> and <hex>");
    }

    #[test]
    fn long_and_odd_input_does_not_panic() {
        let long = "ERROR ".to_string() + &"é".repeat(70_000);
        assert_eq!(classify_stated(&long, LogFormat::Auto), LineSeverity::Error);
        let _ = signature("s", &long);
        let _ = sanitize(&long, 10);
        let _ = signature("s", "{\"msg\":\"\u{0}\"}");
    }
}
