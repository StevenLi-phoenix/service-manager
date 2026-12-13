//! `cert` source (architecture §8.1, §9 "证书将过期"): connects to a TLS endpoint with SNI
//! (`openssl s_client`) or reads a PEM file, exposes `cert.days_left{name}`, and emits
//! `cert.expiring` (warning below `warn_days` = 14, critical below `crit_days` = 3, including
//! expired) when the band worsens and `cert.renewed` when it returns to ok.
//!
//! config: `{ "name"?, "target": "host[:443]", "sni"? } | { "name"?, "file": "/path.pem" }`,
//! optional `warn_days`, `crit_days`, `timeout_s` (15).

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::core::{Ctx, Gauge, Tick};
use super::exec::{run_cmd, run_cmd_input};
use crate::model::event::Severity;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub sni: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default = "d14")]
    pub warn_days: f64,
    #[serde(default = "d3")]
    pub crit_days: f64,
    #[serde(default = "d15")]
    pub timeout_s: u64,
}
fn d14() -> f64 {
    14.0
}
fn d3() -> f64 {
    3.0
}
fn d15() -> u64 {
    15
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    Ok,
    Warn,
    Crit,
}

pub struct Cert {
    pub cfg: CertConfig,
    pub name: String,
    band: Option<Band>,
}

impl Cert {
    pub fn new(id: &str, cfg: CertConfig) -> Result<Cert, String> {
        if cfg.target.is_none() == cfg.file.is_none() {
            return Err("cert: set exactly one of target, file".into());
        }
        if let Some(t) = &cfg.target
            && (t.starts_with('-') || t.is_empty())
        {
            return Err(format!("cert: bad target {t:?}"));
        }
        let name = cfg.name.clone().unwrap_or_else(|| id.to_string());
        Ok(Cert { cfg, name, band: None })
    }

    fn band_of(&self, days: f64) -> Band {
        if days < self.cfg.crit_days {
            Band::Crit
        } else if days < self.cfg.warn_days {
            Band::Warn
        } else {
            Band::Ok
        }
    }

    async fn not_after(&self) -> Result<i64, String> {
        let t = Duration::from_secs(self.cfg.timeout_s.max(1));
        let pem = if let Some(file) = &self.cfg.file {
            tokio::fs::read(file).await.map_err(|e| format!("read {file}: {e}"))?
        } else {
            let target = self.cfg.target.clone().unwrap_or_default();
            let target = if has_port(&target) { target } else { format!("{target}:443") };
            let sni = self.cfg.sni.clone().unwrap_or_else(|| host_of(&target));
            let argv: Vec<String> = ["openssl", "s_client", "-connect", &target, "-servername", &sni].iter().map(|s| s.to_string()).collect();
            let out = run_cmd(&argv, t, 256 * 1024).await.map_err(|e| format!("openssl s_client: {e}"))?;
            first_pem(&out.stdout).ok_or_else(|| format!("no certificate from {target}: {}", out.tail(200).replace('\n', " ")))?
        };
        let argv: Vec<String> = ["openssl", "x509", "-noout", "-enddate"].iter().map(|s| s.to_string()).collect();
        let out = run_cmd_input(&argv, Some(pem), t, 4096).await.map_err(|e| format!("openssl x509: {e}"))?;
        if !out.ok() {
            return Err(format!("openssl x509: {}", out.tail(200)));
        }
        parse_enddate(&out.stdout_str()).ok_or_else(|| format!("unparsable enddate {:?}", out.stdout_str().trim()))
    }

    /// Updates the band; returns the event to emit, if any.
    pub fn observe(&mut self, ctx: &Ctx, not_after_ms: i64, now_ms: i64) -> Option<crate::model::event::Event> {
        let days = (not_after_ms - now_ms) as f64 / 86_400_000.0;
        ctx.set_gauges(vec![Gauge::new("cert.days_left", &[("name", &self.name)], days)]);
        let band = self.band_of(days);
        let prev = self.band.replace(band);
        let data = json!({
            "name": self.name, "target": self.cfg.target, "file": self.cfg.file,
            "days_left": (days * 10.0).round() / 10.0,
            "not_after": crate::util::rfc3339(not_after_ms),
        });
        let ev = match (prev, band) {
            (p, b) if p == Some(b) => return None,
            (None, Band::Ok) => return None,
            (_, Band::Ok) => ctx.event("cert.renewed", Severity::Info),
            (_, Band::Warn) => ctx.event("cert.expiring", Severity::Warning),
            (_, Band::Crit) => ctx.event("cert.expiring", Severity::Critical),
        };
        let mut ev = ev.data(data).correlation(&format!("cert:{}", self.name));
        ev.subject = Some(format!("cert/{}", self.name));
        Some(ev)
    }
}

impl Tick for Cert {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let na = self.not_after().await?;
        if let Some(ev) = self.observe(ctx, na, crate::util::now_ms()) {
            ctx.send(ev);
        }
        Ok(())
    }
}

fn has_port(t: &str) -> bool {
    if let Some(rest) = t.strip_prefix('[') {
        return rest.contains("]:");
    }
    t.matches(':').count() == 1
}

fn host_of(t: &str) -> String {
    if let Some(rest) = t.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string();
    }
    t.rsplit_once(':').map(|(h, _)| h).unwrap_or(t).to_string()
}

/// The first PEM certificate block in `out`.
pub fn first_pem(out: &[u8]) -> Option<Vec<u8>> {
    let s = String::from_utf8_lossy(out);
    let begin = s.find("-----BEGIN CERTIFICATE-----")?;
    let end_marker = "-----END CERTIFICATE-----";
    let end = s[begin..].find(end_marker)? + begin + end_marker.len();
    Some(format!("{}\n", &s[begin..end]).into_bytes())
}

/// `notAfter=Mar  1 12:00:00 2027 GMT` → epoch ms.
pub fn parse_enddate(s: &str) -> Option<i64> {
    let v = s.lines().find_map(|l| l.trim().strip_prefix("notAfter="))?;
    let parts: Vec<&str> = v.split_whitespace().collect();
    let [mon, day, time, year, ..] = parts.as_slice() else { return None };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = MONTHS.iter().position(|x| x == mon)? + 1;
    let d: u32 = day.parse().ok()?;
    let y: i32 = year.parse().ok()?;
    let mut hms = time.split(':').map(|x| x.parse::<u32>().ok());
    let (h, mi, se) = (hms.next()??, hms.next()??, hms.next()??);
    if parts.get(4).is_some_and(|tz| *tz != "GMT" && *tz != "UTC") {
        return None;
    }
    crate::model::event::parse_rfc3339_ms(&format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{se:02}Z"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openssl_enddate() {
        assert_eq!(parse_enddate("notAfter=Mar  1 12:00:00 2027 GMT\n"), crate::model::event::parse_rfc3339_ms("2027-03-01T12:00:00Z"));
        assert_eq!(parse_enddate("notAfter=Dec 31 23:59:59 2030 GMT"), crate::model::event::parse_rfc3339_ms("2030-12-31T23:59:59Z"));
        for bad in ["", "notAfter=", "notAfter=Foo 1 12:00:00 2027 GMT", "notAfter=Mar 1 12:00 2027 GMT", "notAfter=Mar 1 12:00:00 2027 PST"] {
            assert_eq!(parse_enddate(bad), None, "{bad}");
        }
    }

    #[test]
    fn extracts_first_pem_and_target_parts() {
        let out = b"CONNECTED\n-----BEGIN CERTIFICATE-----\nAAA\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nBBB\n-----END CERTIFICATE-----\n";
        assert_eq!(first_pem(out).unwrap(), b"-----BEGIN CERTIFICATE-----\nAAA\n-----END CERTIFICATE-----\n");
        assert!(first_pem(b"no cert").is_none());
        assert!(has_port("a.b:8443") && !has_port("a.b") && has_port("[::1]:443") && !has_port("[::1]"));
        assert_eq!(host_of("a.b:443"), "a.b");
        assert_eq!(host_of("[::1]:443"), "::1");
    }

    #[test]
    fn bands_emit_on_crossings() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx::new("n".into(), tx, Default::default(), "c", "cert");
        let cfg: CertConfig = serde_json::from_value(json!({"target": "example.com"})).unwrap();
        let mut c = Cert::new("c", cfg).unwrap();
        let day = 86_400_000;
        assert!(c.observe(&ctx, 30 * day, 0).is_none());
        assert!(c.observe(&ctx, 20 * day, 0).is_none());
        let e = c.observe(&ctx, 13 * day, 0).unwrap();
        assert_eq!((e.ty.as_str(), e.severity), ("cert.expiring", Severity::Warning));
        assert!(c.observe(&ctx, 12 * day, 0).is_none());
        let e = c.observe(&ctx, -day, 0).unwrap();
        assert_eq!((e.ty.as_str(), e.severity), ("cert.expiring", Severity::Critical));
        assert_eq!(c.observe(&ctx, 90 * day, 0).unwrap().ty, "cert.renewed");
        // first sight already inside the warning band reports
        let mut c2 = Cert::new("c2", serde_json::from_value(json!({"file": "/x.pem"})).unwrap()).unwrap();
        assert_eq!(c2.observe(&ctx, 2 * day, 0).unwrap().severity, Severity::Critical);
        assert!(Cert::new("x", serde_json::from_value(json!({})).unwrap()).is_err());
        assert!(Cert::new("x", serde_json::from_value(json!({"target": "-oops"})).unwrap()).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reads_expiry_from_a_pem_file_when_openssl_exists() {
        let d = std::env::temp_dir().join(format!("sm-cert-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (key, crt) = (d.join("k.pem"), d.join("c.pem"));
        let made = std::process::Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=t", "-days", "10"])
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&crt)
            .output();
        if !made.is_ok_and(|o| o.status.success()) {
            eprintln!("openssl unavailable; skipping");
            return;
        }
        let cfg: CertConfig = serde_json::from_value(json!({"file": crt.to_string_lossy()})).unwrap();
        let c = Cert::new("f", cfg).unwrap();
        let na = c.not_after().await.unwrap();
        let days = (na - crate::util::now_ms()) as f64 / 86_400_000.0;
        assert!((9.9..10.1).contains(&days), "{days}");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
