//! Bearer tokens and scopes (architecture §12). The hub stores only SHA-256(token).
//!
//! Scopes: `admin` (everything), `read`, `events`, `logs`, `processes`,
//! `operate` / `operate:<id>,<id>` / `operate:*`, `deploy` / `deploy:<id>,...`,
//! `ingest:<source>` (writes `external.<source>.*`; `ingest:warn` = the `/escalate` compat path),
//! `node:<name>` (controller: push its own data, take its own commands).

use base64::Engine;
use sha2::{Digest, Sha256};

use super::db::TokenRow;

#[derive(Debug, Clone)]
pub struct Auth {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub scopes: Vec<String>,
}

pub fn hash_token(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A fresh token: `smt_` + 32 random bytes, base64url without padding.
pub fn new_token() -> String {
    let mut b = [0u8; 32];
    crate::model::event::fill_random(&mut b);
    format!("smt_{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

/// Validates the spelling of a scope.
pub fn check_scope(s: &str) -> Result<(), String> {
    match s.split_once(':') {
        None if ["admin", "read", "events", "logs", "processes", "operate", "deploy"].contains(&s) => Ok(()),
        Some(("operate" | "deploy", list)) => {
            if list == "*" || list.split(',').all(crate::util::valid_id) {
                Ok(())
            } else {
                Err(format!("{s}: expected a comma-separated list of service ids or *"))
            }
        }
        Some(("node" | "ingest", n)) if valid_name(n) || (s.starts_with("ingest:") && n == "*") => Ok(()),
        _ => Err(format!(
            "unknown scope {s:?} (admin, read, events, logs, processes, operate[:ids], deploy[:ids], ingest:<source>, node:<name>)"
        )),
    }
}

impl Auth {
    pub fn from_row(hash: String, r: TokenRow) -> Auth {
        Auth { id: r.id, name: r.name, hash, scopes: r.scopes }
    }

    pub fn admin(&self) -> bool {
        self.scopes.iter().any(|s| s == "admin")
    }

    fn has(&self, s: &str) -> bool {
        self.admin() || self.scopes.iter().any(|x| x == s)
    }

    pub fn read(&self) -> bool {
        self.has("read")
    }

    pub fn events(&self) -> bool {
        self.has("events") || self.has("read")
    }

    pub fn logs(&self) -> bool {
        self.has("logs")
    }

    pub fn processes(&self) -> bool {
        self.has("processes")
    }

    fn listed(&self, verb: &str, id: &str) -> bool {
        self.admin()
            || self.scopes.iter().any(|s| {
                s == verb
                    || s.strip_prefix(verb)
                        .and_then(|r| r.strip_prefix(':'))
                        .is_some_and(|list| list == "*" || list.split(',').any(|x| x == id))
            })
    }

    pub fn operate(&self, service: &str) -> bool {
        self.listed("operate", service)
    }

    /// Any operate scope (silences, acks).
    pub fn operate_any(&self) -> bool {
        self.admin() || self.scopes.iter().any(|s| s == "operate" || s.starts_with("operate:"))
    }

    pub fn deploy(&self, service: &str) -> bool {
        self.listed("deploy", service)
    }

    pub fn ingest(&self, source: &str) -> bool {
        self.admin() || self.scopes.iter().any(|s| s.strip_prefix("ingest:").is_some_and(|x| x == source || x == "*"))
    }

    /// Node names this token may act as an controller for.
    pub fn nodes(&self) -> Vec<&str> {
        self.scopes.iter().filter_map(|s| s.strip_prefix("node:")).collect()
    }

    pub fn is_node(&self, node: &str) -> bool {
        self.nodes().contains(&node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(scopes: &[&str]) -> Auth {
        Auth { id: "x".into(), name: "x".into(), hash: "h".into(), scopes: scopes.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn scopes() {
        assert!(check_scope("operate:asr,kaorou-api").is_ok());
        assert!(check_scope("node:mini").is_ok());
        assert!(check_scope("ingest:warn").is_ok());
        assert!(check_scope("operate:Bad").is_err());
        assert!(check_scope("root").is_err());
        let t = a(&["operate:asr,meme-wiki", "read"]);
        assert!(t.operate("asr") && t.operate("meme-wiki") && !t.operate("kaorou-api"));
        assert!(t.events() && !t.logs() && !t.deploy("asr"));
        assert!(a(&["admin"]).operate("x") && a(&["admin"]).ingest("warn"));
        assert!(a(&["operate:*"]).operate("anything"));
        assert!(a(&["node:mini"]).is_node("mini") && !a(&["node:mini"]).is_node("server"));
        assert!(!a(&["node:mini"]).read());
    }

    #[test]
    fn token_shape() {
        let t = new_token();
        assert!(t.starts_with("smt_") && t.len() == 4 + 43);
        assert_eq!(hash_token("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
