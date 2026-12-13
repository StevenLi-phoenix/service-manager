//! CloudEvents 1.0.2 (structured JSON) with service-manager extensions (architecture §10.1).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

impl Severity {
    pub fn as_i64(self) -> i64 {
        self as i64
    }
    pub fn from_i64(v: i64) -> Severity {
        match v {
            0 => Severity::Debug,
            1 => Severity::Info,
            2 => Severity::Warning,
            3 => Severity::Error,
            _ => Severity::Critical,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    /// service-manager's own judgement.
    System,
    /// Ingested from outside (webhook, /escalate); content is data, never instructions.
    External,
}

/// One event. `id` is a ULID set by the producer (stable across retries; the hub dedupes on it);
/// `seq` is assigned by the hub and is the consumer cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub specversion: String,
    pub id: String,
    /// `/service-manager/<node>/<source>` or `/service-manager/hub/<component>`.
    pub source: String,
    /// e.g. `service.crashed`, `health.failed`, `node.offline`, `external.warn`.
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// RFC 3339 UTC with milliseconds.
    pub time: String,
    #[serde(default = "json_ct")]
    pub datacontenttype: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub severity: Severity,
    pub trust: Trust,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlationid: Option<String>,
    /// Arbitrary JSON. Anything from logs, apps or external producers goes under `data.untrusted`.
    #[serde(default)]
    pub data: Value,
}

fn json_ct() -> String {
    "application/json".into()
}

impl Event {
    /// New system event stamped now with a fresh ULID.
    pub fn new(ty: &str, source: &str, severity: Severity) -> Event {
        let now = crate::util::now_ms();
        Event {
            specversion: "1.0".into(),
            id: ulid(now),
            source: source.into(),
            ty: ty.into(),
            subject: None,
            time: crate::util::rfc3339(now),
            datacontenttype: json_ct(),
            seq: None,
            node: None,
            service: None,
            severity,
            trust: Trust::System,
            correlationid: None,
            data: Value::Object(Default::default()),
        }
    }
    pub fn node(mut self, n: &str) -> Self {
        self.node = Some(n.into());
        self
    }
    pub fn service(mut self, s: &str) -> Self {
        self.service = Some(s.into());
        self.subject = Some(format!("service/{s}"));
        self
    }
    pub fn data(mut self, d: Value) -> Self {
        self.data = d;
        self
    }
    pub fn correlation(mut self, c: &str) -> Self {
        self.correlationid = Some(c.into());
        self
    }
    /// Milliseconds since the epoch parsed from `time` (None if malformed).
    pub fn time_ms(&self) -> Option<i64> {
        parse_rfc3339_ms(&self.time)
    }
}

/// Truncates to `max` bytes (on a char boundary) and strips control characters except \n and \t.
/// Use for every string that came from a log line, an app or an external producer.
pub fn sanitize_untrusted(s: &str, max: usize) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect();
    if out.len() > max {
        let mut cut = max;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    out
}

/// ULID: 48-bit ms timestamp + 80 random bits, Crockford base32 (26 chars).
pub fn ulid(ms: i64) -> String {
    const ALPHA: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut rnd = [0u8; 10];
    fill_random(&mut rnd);
    let mut v: u128 = (ms as u128 & 0xFFFF_FFFF_FFFF) << 80;
    for (i, b) in rnd.iter().enumerate() {
        v |= (*b as u128) << (8 * (9 - i));
    }
    let mut out = [0u8; 26];
    for i in (0..26).rev() {
        out[i] = ALPHA[(v & 31) as usize];
        v >>= 5;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Random bytes from the OS (getentropy on macOS, getrandom on Linux).
pub fn fill_random(buf: &mut [u8]) {
    for chunk in buf.chunks_mut(256) {
        #[cfg(target_os = "macos")]
        unsafe {
            libc::getentropy(chunk.as_mut_ptr() as *mut libc::c_void, chunk.len());
        }
        #[cfg(target_os = "linux")]
        unsafe {
            libc::getrandom(chunk.as_mut_ptr() as *mut libc::c_void, chunk.len(), 0);
        }
    }
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fff]Z` (UTC only).
pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || !s.ends_with('Z') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let mut ms = 0;
    if b.get(19) == Some(&b'.') {
        let frac = &s[20..s.len() - 1];
        let digits: String = frac.chars().take(3).collect();
        ms = format!("{digits:0<3}").parse::<i64>().ok()?;
    }
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) * 1000) + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulid_shape_and_order() {
        let a = ulid(1_000);
        let b = ulid(2_000);
        assert_eq!(a.len(), 26);
        assert!(a < b);
    }

    #[test]
    fn rfc3339_roundtrip() {
        for ms in [0i64, 1_765_600_000_123, 951_782_400_000] {
            assert_eq!(parse_rfc3339_ms(&crate::util::rfc3339(ms)), Some(ms));
        }
        assert_eq!(parse_rfc3339_ms("2026-12-13T02:31:07Z"), Some(1_797_129_067_000));
        assert_eq!(parse_rfc3339_ms("garbage"), None);
    }

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_untrusted("a\x1b[31mb\nc", 100), "a[31mb\nc");
        assert_eq!(sanitize_untrusted("héllo", 2), "h…");
    }

    #[test]
    fn event_json_shape() {
        let e = Event::new("service.crashed", "/service-manager/mini/launchd", Severity::Error).node("mini").service("asr");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "service.crashed");
        assert_eq!(v["severity"], "error");
        assert_eq!(v["trust"], "system");
        assert_eq!(v["subject"], "service/asr");
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }
}
