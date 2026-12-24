//! Small Linux/system helpers (no external crates).

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};

static ATOMIC_WRITE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

/// Atomically replace `path` with `body`, creating parent directories.
///
/// A unique temporary file is created with `O_CREAT|O_EXCL|O_NOFOLLOW` and
/// mode 0600 in the same directory, synced before rename, then the directory
/// is synced so the rename survives a crash. All writes in the process are
/// serialized, so concurrent state saves cannot overwrite each other's
/// temporary file or reorder an older snapshot over a newer one.
pub fn write_file_atomic(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let _guard = ATOMIC_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let parent: PathBuf = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent).with_context(|| format!("cannot create {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("usbflow");
    let pid = std::process::id();
    let mut temp: Option<(PathBuf, File)> = None;
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{pid}.{counter}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(file) => {
                if let Err(err) = file.set_permissions(Permissions::from_mode(mode)) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(err)
                        .with_context(|| format!("cannot set mode on {}", candidate.display()));
                }
                temp = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot write {}", candidate.display()))
            }
        }
    }
    let (temp_path, mut file) =
        temp.with_context(|| format!("cannot allocate temporary file for {}", path.display()))?;

    let result = (|| -> Result<()> {
        file.write_all(body)
            .with_context(|| format!("cannot write {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("cannot sync {}", temp_path.display()))?;
        drop(file);
        fs::rename(&temp_path, path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        let dir = File::open(&parent)
            .with_context(|| format!("cannot open {} for sync", parent.display()))?;
        dir.sync_all()
            .with_context(|| format!("cannot sync {}", parent.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

pub fn sysfs_available() -> bool {
    Path::new("/sys/bus/usb/devices").is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_content_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("data.json");
        write_file_atomic(&path, b"first", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        write_file_atomic(&path, b"second", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let leftovers = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }
}
