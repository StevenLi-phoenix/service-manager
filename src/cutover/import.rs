//! `service-manager import-ams [--ams-state ~/srv/.ams] [--out DIR] [--node mini] [--copy-secrets]`
//!
//! Reads every `<ams-state>/services/<id>/service.toml`, writes `<out>/services/<id>.toml`
//! (service-manager declarations) and `<out>/parity.json`, and prints a parity report per service.
//! Read-only towards AMS. Secrets are checked by name (file present and non-empty); with
//! `--copy-secrets` they are copied file to file into this machine's secret store. Values are
//! never read into output.
//! Exit: 0 every service imported or retired, 1 at least one could not be converted.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::json;

use super::ams::{self, Ctx, Parity, RETIRED};
use super::{usage, write_atomic, Layout};
use crate::ctl::{parse_args, CtlError};

pub fn run(p: &mut lexopt::Parser) -> Result<i32, CtlError> {
    let a = parse_args(p, &["ams-state", "out", "node"], &["copy-secrets"])?;
    if !a.pos.is_empty() {
        return Err(usage(format!("import-ams takes no positional arguments (got {:?})", a.pos)));
    }
    let layout = Layout::new(a.val("ams-state"), None);
    let out = a.val("out").map(super::expand_tilde).unwrap_or_else(|| layout.default_decls());
    let node = a.val("node").unwrap_or("mini").to_string();
    if !crate::util::valid_id(&node) {
        return Err(usage(format!("--node {node:?} is not a valid node name")));
    }
    let services_dir = layout.ams_state.join("services");
    let mut ids: Vec<String> = std::fs::read_dir(&services_dir)
        .map_err(|e| CtlError::failed(format!("{}: {e}", services_dir.display()), "pass --ams-state <dir> (on mini: ~/srv/.ams)"))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("service.toml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    ids.sort();
    let ports = ams::load_ports(&layout.ams_state).map_err(|e| CtlError::failed(e, "the AMS ports state is unreadable; inspect it before importing"))?;
    let ctx = Ctx { node: &node, ams_state: &layout.ams_state, var_root: &layout.var_root };

    let mut reports: Vec<Parity> = Vec::new();
    let mut retired = Vec::new();
    let mut written: Vec<PathBuf> = Vec::new();
    for id in &ids {
        if RETIRED.contains(&id.as_str()) {
            retired.push(id.clone());
            continue;
        }
        let path = services_dir.join(id).join("service.toml");
        let decl = match ams::load_decl(&path) {
            Ok(d) => d,
            Err(e) => {
                reports.push(error_report(id, &layout, e));
                continue;
            }
        };
        if &decl.id != id {
            reports.push(error_report(id, &layout, format!("{}: id {:?} differs from its directory name", path.display(), decl.id)));
            continue;
        }
        let (spec, mut rep) = ams::convert(&decl, ports.get(id), &ctx);
        if let Some(spec) = spec {
            let f = out.join("services").join(format!("{id}.toml"));
            let text = toml::to_string_pretty(&spec).map_err(|e| CtlError::failed(format!("{id}: {e}"), ""))?;
            let body = format!("# Imported from AMS {} by `service-manager import-ams`.\n{text}", path.display());
            write_atomic(&f, body.as_bytes(), 0o644).map_err(|e| CtlError::failed(e, "check that --out is writable"))?;
            rep.file = Some(f.display().to_string());
            written.push(f);
            if a.flag("copy-secrets") && !spec.exec.secrets.is_empty() {
                let present: Vec<String> = rep.secrets_present.clone();
                match super::copy_secrets(&layout, id, &present) {
                    Ok(_) => rep.items.push(ams::Item {
                        field: "secrets".into(),
                        ams: present.join(" "),
                        service_manager: format!("copied to {}", layout.state.join("secrets").join(id).display()),
                        level: "mapped".into(),
                        note: String::new(),
                    }),
                    Err(e) => rep.warnings.push(format!("copy-secrets: {e}")),
                }
            }
        }
        reports.push(rep);
    }
    let errors = reports.iter().filter(|r| r.status == "error").count();
    let summary = json!({
        "ams_state": layout.ams_state,
        "out": out,
        "node": node,
        "imported": reports.iter().filter(|r| r.status == "imported").map(|r| &r.id).collect::<Vec<_>>(),
        "retired": retired,
        "errors": errors,
        "services": reports,
    });
    write_atomic(&out.join("parity.json"), serde_json::to_string_pretty(&summary).unwrap_or_default().as_bytes(), 0o644)
        .map_err(|e| CtlError::failed(e, "check that --out is writable"))?;

    if a.json() {
        println!("{summary}");
    } else {
        for r in &reports {
            print_report(r);
        }
        if !retired.is_empty() {
            println!("retired (not imported): {}", retired.join(", "));
        }
        println!(
            "{} imported, {} retired, {} with errors → {} (report: {})",
            reports.len() - errors,
            retired.len(),
            errors,
            out.join("services").display(),
            out.join("parity.json").display()
        );
        if errors > 0 {
            println!("fix the errors in the AMS declarations (or translate those services by hand), then run import-ams again");
        } else {
            println!("next: review the files, `service-manager secret check <id> --local` after --copy-secrets, then `service-manager cutover-from-ams --dry-run`");
        }
    }
    Ok(if errors > 0 { 1 } else { 0 })
}

fn error_report(id: &str, layout: &Layout, e: String) -> Parity {
    Parity {
        id: id.to_string(),
        status: "error".into(),
        desired: "-".into(),
        file: None,
        ams_root: layout.ams_root(id).display().to_string(),
        ams_root_exists: layout.ams_root(id).exists(),
        new_home: layout.new_home(id).display().to_string(),
        ports: BTreeMap::new(),
        env_names: vec![],
        secrets_present: vec![],
        secrets_missing: vec![],
        items: vec![],
        errors: vec![e],
        warnings: vec![],
    }
}

fn print_report(r: &Parity) {
    println!("{}  {}  desired={}{}", r.id, r.status.to_uppercase(), r.desired, r.file.as_ref().map(|f| format!("  → {f}")).unwrap_or_default());
    for i in &r.items {
        let mark = match i.level.as_str() {
            "same" => "=",
            "mapped" => "→",
            "warn" => "!",
            _ => "x",
        };
        let note = if i.note.is_empty() { String::new() } else { format!("  ({})", i.note) };
        if i.ams == i.service_manager {
            println!("  {mark} {:<8} {}{note}", i.field, i.ams);
        } else {
            println!("  {mark} {:<8} {}  ⇒  {}{note}", i.field, i.ams, i.service_manager);
        }
    }
    if !r.secrets_present.is_empty() || !r.secrets_missing.is_empty() {
        println!("  · secrets  present [{}] missing [{}]", r.secrets_present.join(" "), r.secrets_missing.join(" "));
    }
    println!("  · root     {} ({}) ⇒ {}", r.ams_root, if r.ams_root_exists { "exists" } else { "absent" }, r.new_home);
    for w in &r.warnings {
        println!("  ! {w}");
    }
    for e in &r.errors {
        println!("  x {e}");
    }
}
