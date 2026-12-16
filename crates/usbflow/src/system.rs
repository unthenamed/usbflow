//! Small Linux/system helpers (no external crates).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

/// Check effective uid without pulling in `libc`.
pub fn is_root() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2))
                .and_then(|uid| uid.parse::<u32>().ok())
        })
        == Some(0)
}

pub fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

pub fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "usbflow-node".into())
}

pub fn module_loaded(name: &str) -> bool {
    Path::new("/sys/module").join(name).is_dir()
}

/// Load a module if `modprobe` is allowed. Returns true when the module is
/// present afterwards.
pub fn ensure_module(name: &str, allow_modprobe: bool) -> Result<bool> {
    let sysfs_name = name.replace('-', "_");
    if module_loaded(&sysfs_name) {
        return Ok(true);
    }
    if !allow_modprobe {
        return Ok(false);
    }
    match Command::new("modprobe").arg(name).output() {
        Ok(out) if out.status.success() => Ok(module_loaded(&sysfs_name)),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("modprobe {name} failed: {}", stderr.trim());
        }
        Err(err) => Err(err).with_context(|| "cannot execute modprobe"),
    }
}

pub fn write_sysfs(path: &Path, value: &str) -> Result<()> {
    // Sysfs attributes are write-only files that already exist; avoid
    // O_CREAT/O_TRUNC and just open them for writing like the reference
    // usbip tooling does.
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for writing", path.display()))?;
    file.write_all(value.as_bytes())
        .with_context(|| format!("write {value:?} to {}", path.display()))?;
    file.flush().ok();
    Ok(())
}

pub fn sysfs_available() -> bool {
    Path::new("/sys/bus/usb/devices").is_dir()
}
