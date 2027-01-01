//! FlowGuard: built-in per-port USB authorization guard.
//!
//! While a physical port is selected for export, usbflow keeps devices on that
//! exact port unauthorized until `usbip-host` owns them, then authorizes them
//! for the remote session. Devices on unused ports stay authorized for local
//! drivers. Controller `authorized_default` is only cleared for controllers
//! that currently own an enabled port and is restored as soon as their last
//! enabled port is disabled.
//!
//! The previous controller values are persisted so a restart after a crash can
//! restore controllers that are no longer managed. The implementation is pure
//! sysfs policy and has no external package, daemon or CLI dependency.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::sysfs::{controller_number, Sysfs, USBIP_HOST_DRIVER};
use crate::system;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GuardState {
    #[serde(default)]
    original_authorized_default: BTreeMap<u32, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardStatus {
    pub active: bool,
    pub locked_ports: usize,
    pub controllers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct GuardInner {
    original: BTreeMap<u32, bool>,
    active: BTreeSet<u32>,
    last_error: Option<String>,
}

pub struct Guard {
    sysfs: Sysfs,
    state_path: PathBuf,
    inner: Mutex<GuardInner>,
}

impl Guard {
    pub fn new(sysfs: Sysfs, state_path: PathBuf) -> Self {
        let original = match fs::read_to_string(&state_path) {
            Ok(raw) => match serde_json::from_str::<GuardState>(&raw) {
                Ok(state) => state.original_authorized_default,
                Err(err) => {
                    tracing::warn!(path = %state_path.display(), error = %err, "ignoring unreadable guard state");
                    BTreeMap::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => {
                tracing::debug!(path = %state_path.display(), error = %err, "cannot read guard state");
                BTreeMap::new()
            }
        };
        Self {
            sysfs,
            state_path,
            inner: Mutex::new(GuardInner {
                original,
                active: BTreeSet::new(),
                last_error: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GuardInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Reconcile per-controller defaults and per-device authorization with the
    /// current enabled port set.
    pub fn reconcile(&self, enabled: &BTreeSet<String>) -> GuardStatus {
        let mut inner = self.lock();
        let needed: BTreeSet<u32> = enabled
            .iter()
            .filter_map(|busid| controller_number(busid))
            .filter(|busnum| !self.sysfs.controller_is_virtual(*busnum))
            .collect();
        let stale: Vec<u32> = inner
            .original
            .keys()
            .copied()
            .filter(|busnum| !needed.contains(busnum))
            .collect();
        let mut errors = Vec::new();
        let mut state_dirty = false;

        for busnum in &stale {
            let original = inner.original[busnum];
            match self.apply_controller_default(*busnum, original) {
                Ok(()) => {
                    inner.original.remove(busnum);
                    state_dirty = true;
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        for busnum in &needed {
            if !inner.original.contains_key(busnum) {
                if let Some(current) = self.sysfs.authorized_default(*busnum) {
                    inner.original.insert(*busnum, current);
                    state_dirty = true;
                }
            }
            if let Err(err) = self.apply_controller_default(*busnum, false) {
                errors.push(format!("{err:#}"));
            }
        }

        let mut managed: BTreeSet<u32> = needed.clone();
        managed.extend(stale.iter().copied());
        managed.extend(inner.original.keys().copied());

        match self.sysfs.devices() {
            Ok(devices) => {
                for dev in devices {
                    if dev.is_virtual() {
                        continue;
                    }
                    let Some(busnum) = controller_number(&dev.device.busid) else {
                        continue;
                    };
                    if !managed.contains(&busnum) {
                        continue;
                    }
                    let Some(current) = dev.authorized else {
                        continue;
                    };
                    let busid = &dev.device.busid;
                    let is_hub = dev.device.b_device_class == 0x09;
                    let want_authorized = if is_hub {
                        true
                    } else if enabled.contains(busid) {
                        dev.driver.as_deref() == Some(USBIP_HOST_DRIVER)
                    } else {
                        true
                    };
                    if current == want_authorized {
                        continue;
                    }
                    if let Err(err) = self.sysfs.write_device_authorized(busid, want_authorized) {
                        errors.push(format!("{err:#}"));
                    } else {
                        tracing::debug!(
                            busid,
                            authorized = want_authorized,
                            "updated USB device authorization"
                        );
                    }
                }
            }
            Err(err) => errors.push(format!("{err:#}")),
        }

        if state_dirty {
            if let Err(err) = self.save_state(&inner.original) {
                errors.push(format!("{err:#}"));
            }
        }

        let status = GuardStatus {
            active: !needed.is_empty(),
            locked_ports: enabled
                .iter()
                .filter_map(|busid| controller_number(busid))
                .filter(|busnum| needed.contains(busnum))
                .count(),
            controllers: needed.iter().map(|busnum| format!("usb{busnum}")).collect(),
            error: if errors.is_empty() {
                None
            } else {
                Some(errors.join("; "))
            },
        };
        if status.error != inner.last_error {
            if let Some(error) = &status.error {
                tracing::warn!(error = %error, "FlowGuard reconciliation reported errors");
            }
        }
        inner.last_error = status.error.clone();
        inner.active = needed;
        status
    }

    fn apply_controller_default(&self, busnum: u32, want: bool) -> Result<()> {
        match self.sysfs.authorized_default(busnum) {
            Some(current) if current == want => Ok(()),
            Some(_) => {
                self.sysfs.write_authorized_default(busnum, want)?;
                tracing::debug!(
                    busnum,
                    authorized = want,
                    "updated controller authorization default"
                );
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn save_state(&self, original: &BTreeMap<u32, bool>) -> Result<()> {
        let state = GuardState {
            original_authorized_default: original.clone(),
        };
        let body = serde_json::to_vec_pretty(&state)?;
        system::write_file_atomic(&self.state_path, &body, 0o600)
    }

    pub fn status(&self, enabled: &BTreeSet<String>) -> GuardStatus {
        let inner = self.lock();
        let locked_ports = enabled
            .iter()
            .filter_map(|busid| controller_number(busid))
            .filter(|busnum| inner.active.contains(busnum))
            .count();
        GuardStatus {
            active: !inner.active.is_empty(),
            locked_ports,
            controllers: inner
                .active
                .iter()
                .map(|busnum| format!("usb{busnum}"))
                .collect(),
            error: inner.last_error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn write(dir: &Path, name: &str, value: &str) {
        fs::write(dir.join(name), value).unwrap();
    }

    fn fake_device(root: &Path, busid: &str, authorized: &str, driver: Option<&str>) {
        let dev = root.join("bus/usb/devices").join(busid);
        fs::create_dir_all(&dev).unwrap();
        write(&dev, "idVendor", "1234\n");
        write(&dev, "idProduct", "5678\n");
        write(&dev, "bDeviceClass", "00\n");
        write(&dev, "authorized", authorized);
        if let Some(driver) = driver {
            let dir = root.join("bus/usb/drivers").join(driver);
            fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(&dir, dev.join("driver")).unwrap();
        }
    }

    fn fake_controller(root: &Path, busnum: u32, authorized_default: &str) {
        let ctrl = root.join(format!("bus/usb/devices/usb{busnum}"));
        fs::create_dir_all(&ctrl).unwrap();
        write(&ctrl, "bDeviceClass", "09\n");
        write(&ctrl, "authorized_default", authorized_default);
    }

    fn set(busids: &[&str]) -> BTreeSet<String> {
        busids.iter().map(|busid| busid.to_string()).collect()
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel))
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn locks_only_enabled_port_and_keeps_unused_port_authorized() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "1\n");
        fake_device(root, "1-2", "1\n", Some("usbhid"));
        fake_device(root, "1-3", "1\n", Some("usbhid"));
        let sysfs = Sysfs::with_root(root);
        let guard = Guard::new(sysfs, root.join("guard.json"));

        let status = guard.reconcile(&set(&["1-2"]));
        assert!(status.active);
        assert_eq!(status.locked_ports, 1);
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "0");
        assert_eq!(read(root, "bus/usb/devices/1-2/authorized"), "0");
        assert_eq!(read(root, "bus/usb/devices/1-3/authorized"), "1");
    }

    #[test]
    fn authorizes_enabled_port_after_usbip_host_bind() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "1\n");
        fake_device(root, "1-2", "0\n", Some("usbip-host"));
        let sysfs = Sysfs::with_root(root);
        let guard = Guard::new(sysfs, root.join("guard.json"));

        guard.reconcile(&set(&["1-2"]));
        assert_eq!(read(root, "bus/usb/devices/1-2/authorized"), "1");
    }

    #[test]
    fn disabling_last_port_restores_controller_and_releases_device() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "1\n");
        fake_device(root, "1-2", "1\n", Some("usbhid"));
        let sysfs = Sysfs::with_root(root);
        let guard = Guard::new(sysfs, root.join("guard.json"));

        guard.reconcile(&set(&["1-2"]));
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "0");
        guard.reconcile(&BTreeSet::new());
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "1");
        assert_eq!(read(root, "bus/usb/devices/1-2/authorized"), "1");
    }

    #[test]
    fn restores_persisted_controller_default_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "1\n");
        fake_device(root, "1-2", "1\n", Some("usbhid"));
        let sysfs = Sysfs::with_root(root);
        let state_path = root.join("guard.json");
        {
            let guard = Guard::new(sysfs.clone(), state_path.clone());
            guard.reconcile(&set(&["1-2"]));
        }
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "0");

        // Simulate a new process whose enabled port selection is now empty.
        let guard = Guard::new(sysfs, state_path);
        guard.reconcile(&BTreeSet::new());
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "1");
    }

    #[test]
    fn hubs_stay_authorized_and_untouched_controller_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "1\n");
        fake_controller(root, 2, "1\n");
        let hub = root.join("bus/usb/devices/1-4");
        fs::create_dir_all(&hub).unwrap();
        write(&hub, "idVendor", "1d6b\n");
        write(&hub, "idProduct", "0002\n");
        write(&hub, "bDeviceClass", "09\n");
        write(&hub, "authorized", "1\n");
        fake_device(root, "2-2", "0\n", Some("usbhid"));

        let sysfs = Sysfs::with_root(root);
        let guard = Guard::new(sysfs, root.join("guard.json"));
        guard.reconcile(&set(&["1-2"]));
        assert_eq!(read(root, "bus/usb/devices/1-4/authorized"), "1");
        // Controller 2 is not managed, so its device policy stays untouched.
        assert_eq!(read(root, "bus/usb/devices/usb2/authorized_default"), "1");
        assert_eq!(read(root, "bus/usb/devices/2-2/authorized"), "0");
    }

    #[test]
    fn preserves_controller_default_that_was_already_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fake_controller(root, 1, "0\n");
        let sysfs = Sysfs::with_root(root);
        let guard = Guard::new(sysfs, root.join("guard.json"));
        guard.reconcile(&set(&["1-2"]));
        guard.reconcile(&BTreeSet::new());
        assert_eq!(read(root, "bus/usb/devices/usb1/authorized_default"), "0");
    }
}
