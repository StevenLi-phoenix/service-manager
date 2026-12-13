//! Metric-only sources (architecture §8.1):
//!
//! - `caddy`: tails a Caddy JSON access log; cumulative counters `caddy.requests{site, class}`
//!   (class `1xx`..`5xx`) — the hub derives per-site and per-status-class rates.
//!   config: `{ "path": "/var/log/caddy/access.log", "max_sites"?: 200 }`
//! - `prometheus`: scrapes a text-format endpoint and keeps allow-listed series as gauges.
//!   config: `{ "url": "http://127.0.0.1:9100/metrics", "allow": ["node_load1", "go_*"],
//!   "timeout_s"?: 10, "max_series"?: 500 }`
//!
//! Neither emits events; their output is `Sources::gauges()`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use super::core::{Ctx, Gauge, Tick, lock};
use super::exec::http_get;
use super::tail::FileTail;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaddyConfig {
    pub path: String,
    #[serde(default = "d200")]
    pub max_sites: usize,
}
fn d200() -> usize {
    200
}

pub struct Caddy {
    cfg: CaddyConfig,
    tail: Arc<Mutex<FileTail>>,
    counts: BTreeMap<(String, String), u64>,
    sites: std::collections::HashSet<String>,
}

impl Caddy {
    pub fn new(cfg: CaddyConfig) -> Caddy {
        let tail = Arc::new(Mutex::new(FileTail::new(&cfg.path)));
        Caddy { cfg, tail, counts: BTreeMap::new(), sites: Default::default() }
    }

    /// Counts one access-log line; non-JSON and non-access lines are ignored.
    pub fn count(&mut self, line: &str) {
        let Ok(serde_json::Value::Object(o)) = serde_json::from_str::<serde_json::Value>(line) else { return };
        let Some(status) = o.get("status").and_then(|s| s.as_u64()) else { return };
        let Some(host) = o.get("request").and_then(|r| r.get("host")).and_then(|h| h.as_str()) else { return };
        let site = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let site: String = site.chars().filter(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c)).take(253).collect();
        let class = match status {
            100..=599 => format!("{}xx", status / 100),
            _ => "other".into(),
        };
        let site = if self.sites.contains(&site) || self.sites.len() < self.cfg.max_sites {
            self.sites.insert(site.clone());
            site
        } else {
            "other".into()
        };
        *self.counts.entry((site, class)).or_default() += 1;
    }

    pub fn gauges(&self) -> Vec<Gauge> {
        self.counts.iter().map(|((site, class), n)| Gauge::counter("caddy.requests", &[("site", site), ("class", class)], *n as f64)).collect()
    }
}

impl Tick for Caddy {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let tail = self.tail.clone();
        let b = tokio::task::spawn_blocking(move || lock(&tail).read_new())
            .await
            .map_err(|e| format!("read task: {e}"))?
            .map_err(|e| format!("read {}: {e}", self.cfg.path))?;
        for l in &b.lines {
            self.count(l);
        }
        ctx.set_gauges(self.gauges());
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromConfig {
    pub url: String,
    pub allow: Vec<String>,
    #[serde(default = "d10")]
    pub timeout_s: u64,
    #[serde(default = "d500")]
    pub max_series: usize,
}
fn d10() -> u64 {
    10
}
fn d500() -> usize {
    500
}

fn allowed(allow: &[String], name: &str) -> bool {
    allow.iter().any(|a| match a.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => a == name,
    })
}

/// Parses Prometheus text exposition format, keeping allow-listed samples (at most `max`).
pub fn parse_prom(text: &str, allow: &[String], max: usize) -> Vec<Gauge> {
    let mut out = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name_end = line.find(|c: char| c == '{' || c.is_whitespace()).unwrap_or(line.len());
        let name = &line[..name_end];
        if name.is_empty() || !allowed(allow, name) {
            continue;
        }
        let mut rest = &line[name_end..];
        let mut labels = vec![];
        if let Some(r) = rest.strip_prefix('{') {
            let Some((l, after)) = parse_labels(r) else { continue };
            labels = l;
            rest = after;
        }
        let Some(v) = rest.split_whitespace().next() else { continue };
        let value = match v {
            "+Inf" => f64::INFINITY,
            "-Inf" => f64::NEG_INFINITY,
            "NaN" => f64::NAN,
            v => match v.parse::<f64>() {
                Ok(f) => f,
                Err(_) => continue,
            },
        };
        out.push(Gauge { name: name.to_string(), labels, value, cumulative: name.ends_with("_total") });
        if out.len() >= max {
            break;
        }
    }
    out
}

/// `a="x",b="y\"z"}` → labels and the text after `}`.
fn parse_labels(s: &str) -> Option<(Vec<(String, String)>, &str)> {
    let mut labels = vec![];
    let mut rest = s;
    loop {
        rest = rest.trim_start_matches([' ', ',']);
        if let Some(after) = rest.strip_prefix('}') {
            return Some((labels, after));
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim().to_string();
        let r = rest[eq + 1..].trim_start().strip_prefix('"')?;
        let mut val = String::new();
        let mut chars = r.char_indices();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some((_, 'n')) => val.push('\n'),
                    Some((_, c2)) => val.push(c2),
                    None => return None,
                },
                '"' => {
                    end = Some(i + 1);
                    break;
                }
                c => val.push(c),
            }
        }
        rest = &r[end?..];
        labels.push((key, val));
    }
}

pub struct Prometheus {
    cfg: PromConfig,
}

impl Prometheus {
    pub fn new(cfg: PromConfig) -> Result<Prometheus, String> {
        if !(cfg.url.starts_with("http://") || cfg.url.starts_with("https://")) {
            return Err(format!("prometheus: bad url {:?}", cfg.url));
        }
        if cfg.allow.is_empty() {
            return Err("prometheus: allow list is empty".into());
        }
        Ok(Prometheus { cfg })
    }
}

impl Tick for Prometheus {
    async fn tick(&mut self, ctx: &Ctx) -> Result<(), String> {
        let (status, body) = http_get(&self.cfg.url, Duration::from_secs(self.cfg.timeout_s.max(1)), 8 << 20).await.map_err(|e| match e {
            super::exec::HttpErr::Setup(e) | super::exec::HttpErr::Target(e) => format!("scrape: {e}"),
        })?;
        if !(200..300).contains(&status) {
            return Err(format!("scrape: HTTP {status}"));
        }
        ctx.set_gauges(parse_prom(&String::from_utf8_lossy(&body), &self.cfg.allow, self.cfg.max_series));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caddy_counts_sites_and_classes() {
        let mut c = Caddy::new(CaddyConfig { path: "/nonexistent".into(), max_sites: 2 });
        for l in [
            r#"{"level":"info","request":{"host":"A.example:443"},"status":200}"#,
            r#"{"request":{"host":"a.example"},"status":502}"#,
            r#"{"request":{"host":"b.example"},"status":404}"#,
            r#"{"request":{"host":"c.example"},"status":200}"#,
            r#"{"msg":"tls handshake"}"#,
            "not json",
        ] {
            c.count(l);
        }
        let g = c.gauges();
        let get = |s: &str, cl: &str| g.iter().find(|x| x.labels == vec![("site".into(), s.into()), ("class".into(), cl.into())]).map(|x| x.value);
        assert_eq!(get("a.example", "2xx"), Some(1.0));
        assert_eq!(get("a.example", "5xx"), Some(1.0));
        assert_eq!(get("b.example", "4xx"), Some(1.0));
        assert_eq!(get("other", "2xx"), Some(1.0));
    }

    #[test]
    fn prometheus_text_format() {
        let text = "# HELP x\n# TYPE node_load1 gauge\nnode_load1 0.5\ngo_goroutines{job=\"a\",path=\"q\\\"x\"} 12 1700000000\nother_metric 3\nbad{ 1\ngo_x NaN\n";
        let g = parse_prom(text, &["node_load1".into(), "go_*".into()], 10);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0], Gauge::new("node_load1", &[], 0.5));
        assert_eq!(g[1], Gauge::new("go_goroutines", &[("job", "a"), ("path", "q\"x")], 12.0));
        assert!(g[2].value.is_nan());
        assert_eq!(parse_prom(text, &["go_*".into()], 1).len(), 1);
        assert!(Prometheus::new(PromConfig { url: "file:///x".into(), allow: vec!["a".into()], timeout_s: 1, max_series: 1 }).is_err());
    }
}
