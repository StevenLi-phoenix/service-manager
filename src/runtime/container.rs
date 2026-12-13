//! Declaration → container (architecture §5.3): node policy checks and the Engine API
//! `POST /containers/create` body. Remote requests never pass Engine API fields through;
//! everything here is built from the narrow `DockerOpts`.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::model::spec::{Restart, ServiceSpec};

pub const REVISION_LABEL: &str = "service-manager.revision";
pub const HASH_LABEL: &str = "service-manager.spec-hash";

/// What the node allows declarations to use (controller.toml `[docker]`).
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub volume_roots: Vec<String>,
    pub devices: Vec<String>,
    pub cap_add: Vec<String>,
}

pub fn managed_name(id: &str) -> String {
    format!("service-manager-{id}")
}

fn tailnet_or_loopback(ip: &str) -> bool {
    if ip == "127.0.0.1" || ip == "::1" {
        return true;
    }
    if let Ok(v4) = ip.parse::<std::net::Ipv4Addr>() {
        let o = v4.octets();
        return o[0] == 100 && (64..128).contains(&o[1]); // 100.64.0.0/10
    }
    if let Ok(v6) = ip.parse::<std::net::Ipv6Addr>() {
        let s = v6.segments();
        return s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0; // fd7a:115c:a1e0::/48
    }
    false
}

#[derive(Debug, PartialEq)]
pub struct Port {
    pub ip: String,
    pub host: u16,
    pub container: u16,
    pub proto: String,
}

pub fn parse_port(s: &str) -> Result<Port, String> {
    let (main, proto) = match s.rsplit_once('/') {
        Some((m, p)) if p == "tcp" || p == "udp" => (m, p.to_string()),
        Some(_) => return Err(format!("port {s:?}: protocol must be tcp or udp")),
        None => (s, "tcp".to_string()),
    };
    // IPv6 host IPs are bracketed: [fd7a:…]:8080:80
    let (ip, rest) = if let Some(r) = main.strip_prefix('[') {
        let (ip, rest) = r.split_once("]:").ok_or_else(|| format!("port {s:?}: bad [ip]"))?;
        (ip.to_string(), rest)
    } else {
        let (ip, rest) = main.split_once(':').ok_or_else(|| format!("port {s:?}: use HOST_IP:HOST_PORT:CONTAINER_PORT"))?;
        (ip.to_string(), rest)
    };
    let (h, c) = rest.split_once(':').ok_or_else(|| format!("port {s:?}: use HOST_IP:HOST_PORT:CONTAINER_PORT"))?;
    if !tailnet_or_loopback(&ip) {
        return Err(format!("port {s:?}: host IP must be 127.0.0.1 or a tailnet address"));
    }
    let p = |x: &str| x.parse::<u16>().ok().filter(|v| *v > 0).ok_or_else(|| format!("port {s:?}: bad port number {x:?}"));
    Ok(Port { ip, host: p(h)?, container: p(c)?, proto })
}

fn check_volume(v: &str, policy: &Policy) -> Result<(String, String, bool), String> {
    let parts: Vec<&str> = v.split(':').collect();
    let (src, dst, ro) = match parts.as_slice() {
        [s, d] => (*s, *d, false),
        [s, d, "ro"] => (*s, *d, true),
        [s, d, "rw"] => (*s, *d, false),
        _ => return Err(format!("volume {v:?}: use SRC:/path[:ro]")),
    };
    if !dst.starts_with('/') {
        return Err(format!("volume {v:?}: container path must be absolute"));
    }
    if src.starts_with('/') {
        if src.split('/').any(|c| c == ".." || c == ".") {
            return Err(format!("volume {v:?}: no . or .. in host paths"));
        }
        let ok = policy.volume_roots.iter().any(|r| {
            let r = r.trim_end_matches('/');
            src == r || src.starts_with(&format!("{r}/"))
        });
        if !ok {
            return Err(format!("volume {v:?}: host path is outside the node's allowed roots {:?}", policy.volume_roots));
        }
    } else if src.is_empty() || !src.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
        return Err(format!("volume {v:?}: bad volume name"));
    }
    Ok((src.to_string(), dst.to_string(), ro))
}

/// Checks a docker declaration against the node policy; returns the list of problems.
pub fn check(spec: &ServiceSpec, policy: &Policy) -> Result<(), String> {
    let d = &spec.docker;
    let mut errs = vec![];
    if d.container.is_none() {
        match &d.image {
            Some(img) if img.contains("@sha256:") && img.rsplit("@sha256:").next().is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) => {}
            Some(img) => errs.push(format!("image {img:?} must be pinned by digest (repo@sha256:<64 hex>)")),
            None => errs.push("docker.image is required".to_string()),
        }
    } else if !(d.image.is_none() && d.ports.is_empty() && d.volumes.is_empty() && d.network.is_none() && d.cap_add.is_empty() && d.devices.is_empty() && d.user.is_none()) {
        errs.push("docker.container adopts an existing container; image/ports/volumes/network/cap_add/devices/user cannot be set".into());
    }
    for p in &d.ports {
        if let Err(e) = parse_port(p) {
            errs.push(e);
        }
    }
    for v in &d.volumes {
        if let Err(e) = check_volume(v, policy) {
            errs.push(e);
        }
    }
    if let Some(n) = &d.network {
        if n == "host" || n.starts_with("container:") {
            errs.push(format!("network {n:?} is not allowed"));
        }
    }
    for c in &d.cap_add {
        let c = c.trim_start_matches("CAP_");
        if !policy.cap_add.iter().any(|a| a.trim_start_matches("CAP_").eq_ignore_ascii_case(c)) {
            errs.push(format!("cap_add {c:?} is not in the node allowlist {:?}", policy.cap_add));
        }
    }
    for dev in &d.devices {
        if !policy.devices.contains(dev) {
            errs.push(format!("device {dev:?} is not in the node allowlist {:?}", policy.devices));
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs.join("; ")) }
}

fn restart_policy(spec: &ServiceSpec) -> Value {
    match spec.docker.restart.unwrap_or(spec.launchd.restart) {
        Restart::Always => json!({"Name": "unless-stopped"}),
        Restart::OnFailure => json!({"Name": "on-failure"}),
        Restart::Never => json!({"Name": "no"}),
    }
}

/// `POST /containers/create` body. `secrets` are (NAME, value) pairs added to Env.
pub fn create_body(spec: &ServiceSpec, revision: i64, secrets: &[(String, String)], policy: &Policy) -> Result<(Value, String), String> {
    check(spec, policy)?;
    let d = &spec.docker;
    let mut env: Vec<String> = spec.exec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    for (k, v) in secrets {
        env.push(format!("{k}={v}"));
    }
    let mut exposed = serde_json::Map::new();
    let mut bindings = serde_json::Map::new();
    for p in &d.ports {
        let p = parse_port(p)?;
        let key = format!("{}/{}", p.container, p.proto);
        exposed.insert(key.clone(), json!({}));
        let e = bindings.entry(key).or_insert_with(|| json!([]));
        if let Value::Array(a) = e {
            a.push(json!({"HostIp": p.ip, "HostPort": p.host.to_string()}));
        }
    }
    let mut mounts = vec![];
    for v in &d.volumes {
        let (src, dst, ro) = check_volume(v, policy)?;
        let ty = if src.starts_with('/') { "bind" } else { "volume" };
        mounts.push(json!({"Type": ty, "Source": src, "Target": dst, "ReadOnly": ro}));
    }
    let devices: Vec<Value> = d.devices.iter().map(|p| json!({"PathOnHost": p, "PathInContainer": p, "CgroupPermissions": "rwm"})).collect();
    let keep = spec.logs.keep.max(1);
    let max_size = (spec.logs.max_bytes / keep as u64).max(1 << 20);
    let mut host = json!({
        "RestartPolicy": restart_policy(spec),
        "CapDrop": ["ALL"],
        "CapAdd": d.cap_add,
        "SecurityOpt": ["no-new-privileges"],
        "Privileged": false,
        "PortBindings": bindings,
        "Mounts": mounts,
        "Devices": devices,
        "LogConfig": {"Type": "local", "Config": {"max-size": max_size.to_string(), "max-file": (keep + 1).to_string()}},
        "Init": true,
    });
    if let Some(n) = &d.network {
        host["NetworkMode"] = json!(n);
    }
    let mut body = json!({
        "Image": d.image,
        "Env": env,
        "Labels": {},
        "ExposedPorts": exposed,
        "StopTimeout": spec.launchd.stop_timeout_s,
        "HostConfig": host,
    });
    if !spec.exec.argv.is_empty() {
        body["Cmd"] = json!(spec.exec.argv);
    }
    if let Some(w) = &spec.exec.workdir {
        body["WorkingDir"] = json!(w);
    }
    if let Some(u) = &d.user {
        body["User"] = json!(u);
    }
    // The hash covers everything that would change the container, secrets included; it is
    // only visible to docker-group users, who can read Env anyway.
    let hash = {
        let mut h = Sha256::new();
        h.update(serde_json::to_vec(&body).unwrap_or_default());
        let full = h.finalize();
        full.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>()
    };
    body["Labels"] = json!({
        super::docker::LABEL: spec.id,
        REVISION_LABEL: revision.to_string(),
        HASH_LABEL: hash,
    });
    Ok((body, hash))
}

/// Splits Docker's multiplexed log stream (8-byte headers: stream, 0, 0, 0, u32 BE length)
/// into (stdout, stderr). A TTY container sends raw bytes; those go to stdout.
pub fn demux(b: &[u8]) -> (String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut i = 0;
    let looks_muxed = b.len() >= 8 && b[0] <= 2 && b[1] == 0 && b[2] == 0 && b[3] == 0;
    if !looks_muxed {
        return (String::from_utf8_lossy(b).into_owned(), String::new());
    }
    while i + 8 <= b.len() {
        let n = u32::from_be_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        let end = (i + 8 + n).min(b.len());
        let chunk = &b[i + 8..end];
        if b[i] == 2 { err.extend_from_slice(chunk) } else { out.extend_from_slice(chunk) }
        i = end;
    }
    (String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMG: &str = "ghcr.io/x/y@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn spec() -> ServiceSpec {
        let mut s: ServiceSpec = serde_json::from_value(json!({
            "id": "web", "node": "server", "runtime": "docker",
            "exec": {"argv": ["serve", "--port", "80"], "env": {"A": "1"}, "secrets": ["TOKEN"]},
        }))
        .unwrap();
        s.docker.image = Some(IMG.into());
        s
    }

    #[test]
    fn policy_checks() {
        let pol = Policy { volume_roots: vec!["/srv/data".into()], devices: vec!["/dev/dri".into()], cap_add: vec!["NET_BIND_SERVICE".into()] };
        let mut s = spec();
        assert!(check(&s, &pol).is_ok());
        s.docker.image = Some("nginx:latest".into());
        assert!(check(&s, &pol).unwrap_err().contains("digest"));
        s.docker.image = Some(IMG.into());
        s.docker.ports = vec!["0.0.0.0:80:80".into()];
        assert!(check(&s, &pol).unwrap_err().contains("127.0.0.1 or a tailnet"));
        s.docker.ports = vec!["127.0.0.1:8080:80".into(), "100.101.102.103:53:53/udp".into(), "[fd7a:115c:a1e0::1]:9:9".into()];
        assert!(check(&s, &pol).is_ok(), "{:?}", check(&s, &pol));
        s.docker.volumes = vec!["/etc:/etc".into()];
        assert!(check(&s, &pol).unwrap_err().contains("allowed roots"));
        s.docker.volumes = vec!["/srv/data/../../etc:/x".into()];
        assert!(check(&s, &pol).is_err());
        s.docker.volumes = vec!["/srv/data/web:/data:ro".into(), "webcache:/cache".into()];
        assert!(check(&s, &pol).is_ok());
        s.docker.network = Some("host".into());
        assert!(check(&s, &pol).is_err());
        s.docker.network = None;
        s.docker.cap_add = vec!["SYS_ADMIN".into()];
        assert!(check(&s, &pol).unwrap_err().contains("allowlist"));
        s.docker.cap_add = vec!["NET_BIND_SERVICE".into()];
        s.docker.devices = vec!["/dev/mem".into()];
        assert!(check(&s, &pol).is_err());
        s.docker.devices = vec!["/dev/dri".into()];
        assert!(check(&s, &pol).is_ok());
        // Adopting an existing container forbids creation parameters.
        let mut a = spec();
        a.docker.image = None;
        a.docker.container = Some("dsh-event".into());
        assert!(check(&a, &pol).is_ok());
        a.docker.ports = vec!["127.0.0.1:1:1".into()];
        assert!(check(&a, &pol).is_err());
    }

    #[test]
    fn create_body_shape() {
        let pol = Policy { volume_roots: vec!["/srv".into()], ..Default::default() };
        let mut s = spec();
        s.docker.ports = vec!["127.0.0.1:8080:80".into()];
        s.docker.volumes = vec!["/srv/web:/data:ro".into()];
        let (b, hash) = create_body(&s, 7, &[("TOKEN".into(), "v".into())], &pol).unwrap();
        assert_eq!(b["Image"], IMG);
        assert_eq!(b["Cmd"], json!(["serve", "--port", "80"]));
        assert_eq!(b["Env"], json!(["A=1", "TOKEN=v"]));
        assert_eq!(b["HostConfig"]["CapDrop"], json!(["ALL"]));
        assert_eq!(b["HostConfig"]["Privileged"], false);
        assert_eq!(b["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
        assert_eq!(b["HostConfig"]["LogConfig"]["Type"], "local");
        assert_eq!(b["HostConfig"]["PortBindings"]["80/tcp"][0]["HostIp"], "127.0.0.1");
        assert_eq!(b["HostConfig"]["Mounts"][0]["ReadOnly"], true);
        assert_eq!(b["Labels"]["service-manager.service"], "web");
        assert_eq!(b["Labels"]["service-manager.revision"], "7");
        assert_eq!(b["Labels"]["service-manager.spec-hash"], hash);
        let (_, h2) = create_body(&s, 7, &[("TOKEN".into(), "other".into())], &pol).unwrap();
        assert_ne!(hash, h2, "a secret change recreates the container");
    }

    #[test]
    fn demux_streams() {
        let mut b = vec![1, 0, 0, 0, 0, 0, 0, 3];
        b.extend_from_slice(b"hi\n");
        b.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 4]);
        b.extend_from_slice(b"err\n");
        assert_eq!(demux(&b), ("hi\n".into(), "err\n".into()));
        assert_eq!(demux(b"plain tty\n"), ("plain tty\n".into(), String::new()));
    }
}
