//! Private files and directories: everything the controller writes under its state directory is
//! owned by us, directories 0700, files 0600, replaced atomically (write temp + rename).

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Creates `dir` (and parents) and forces mode 0700 on `dir` itself.
pub fn mkdir_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mode = std::fs::metadata(dir)?.permissions().mode() & 0o777;
    if mode != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// Creates `dir` (and parents) with default permissions (log directories, LaunchAgents).
pub fn mkdir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Atomically replaces `path` with `data`, mode `mode` (temp file in the same directory,
/// fsync, rename). The temp file is created with the final mode, so the value is never
/// readable by others, not even briefly.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("path has no parent"))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut rnd = [0u8; 6];
    crate::model::event::fill_random(&mut rnd);
    let tmp = dir.join(format!(".{name}.tmp.{}", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        // create_new honours the umask; force the exact mode.
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
/// Writes only when the content differs; returns whether the file changed.
pub fn write_if_changed(path: &Path, data: &[u8], mode: u32) -> std::io::Result<bool> {
    if let Ok(old) = std::fs::read(path) {
        if old == data {
            let cur = std::fs::metadata(path)?.permissions().mode() & 0o7777;
            if cur != mode {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
            }
            return Ok(false);
        }
    }
    write_atomic(path, data, mode)?;
    Ok(true)
}

/// Reads a file that must be owned by us with no group/other permission bits (token).
pub fn read_owner_only(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let md = f.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    let euid = unsafe { libc::geteuid() };
    if md.uid() != euid {
        return Err(format!("{} is owned by uid {}, expected {euid}; refusing", path.display(), md.uid()));
    }
    if md.mode() & 0o077 != 0 {
        return Err(format!("{} has mode {:o}; it must be 0600 (chmod 600)", path.display(), md.mode() & 0o7777));
    }
    if !md.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(buf)
}

/// `~` expansion for config paths.
pub fn expand_home(p: &str) -> std::path::PathBuf {
    if p == "~" {
        return crate::paths::home();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return crate::paths::home().join(rest);
    }
    std::path::PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_private_write() {
        let d = std::env::temp_dir().join(format!("sm-fsutil-{}", std::process::id()));
        mkdir_private(&d).unwrap();
        let f = d.join("x");
        write_atomic(&f, b"one", 0o600).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!write_if_changed(&f, b"one", 0o600).unwrap());
        assert!(write_if_changed(&f, b"two", 0o600).unwrap());
        assert_eq!(read_owner_only(&f).unwrap(), b"two");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_owner_only(&f).unwrap_err().contains("0600"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
