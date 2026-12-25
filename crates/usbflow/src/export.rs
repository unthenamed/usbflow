//! Bind/unbind a USB device to/from the kernel `usbip-host` stub driver.
//!
//! The kernel stub does the actual USB/IP data plane; this module only drives
//! the sysfs control files. The sequence mirrors the reference `usbip` tool:
//!
//! bind:
//!   echo "<busid>" > /sys/bus/usb/drivers/<current>/unbind
//!   echo "add <busid>" > /sys/bus/usb/drivers/usbip-host/match_busid
//!   echo "<busid>" > /sys/bus/usb/drivers/usbip-host/bind
//!   authorize the device after usbip-host owns it (USBGuard workaround)
//!
//! unbind:
//!   echo "-1" > <device>/usbip_sockfd        (stop an active session)
//!   echo "<busid>" > /sys/bus/usb/drivers/usbip-host/unbind
//!   echo "del <busid>" > .../usbip-host/match_busid
//!   echo "<busid>" > .../usbip-host/rebind   (reprobe normal drivers)

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use usbip_proto::{SDEV_ST_USED, ST_DEV_BUSY};

use crate::sysfs::{is_safe_busid, LocalDevice, Sysfs, USBIP_HOST_DRIVER};
use crate::system;

#[derive(Debug, Clone)]
pub struct BindInfo {
    pub busid: String,
    pub original_driver: Option<String>,
    /// True when someone else had already bound the device to usbip-host.
    pub already_bound: bool,
}

/// Serializes all bind/unbind/arm/disarm sysfs transitions across the
/// port manager and the USB/IP server in this process.
static EXPORT_OPS_LOCK: Mutex<()> = Mutex::new(());

fn export_lock() -> std::sync::MutexGuard<'static, ()> {
    EXPORT_OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn match_attr(sysfs: &Sysfs) -> std::path::PathBuf {
    sysfs.usbip_host_dir().join("match_busid")
}

/// Register a busid as a port the stub driver may claim, even while the port
/// is empty. The kernel keeps this entry until `disarm`, so a device that
/// appears later can be claimed without waiting for a udev-triggered bind.
pub fn arm(sysfs: &Sysfs, busid: &str) -> Result<()> {
    let _guard = export_lock();
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    system::write_sysfs(&match_attr(sysfs), &format!("add {busid}"))
        .with_context(|| format!("cannot arm USB port {busid}"))
}

/// Remove a busid from the stub match table.
///
/// The kernel only clears a table entry on `del` when its status is
/// `STUB_BUSID_OTHER`, which is set by the `rebind` attribute. An empty,
/// pre-armed port (status `ADDED`) therefore stays armed; the port manager
/// releases the device as soon as one appears. Never `del` a bound entry:
/// that moves it to `REMOV` while the device is still claimed and a later
/// unbind hits `BUG()` in `stub_disconnect()`.
pub fn disarm(sysfs: &Sysfs, busid: &str) -> Result<()> {
    let _guard = export_lock();
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    if let Some(dev) = sysfs.find(busid)? {
        if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
            bail!("refusing to disarm {busid}: the device is still bound to usbip-host");
        }
    }
    system::write_sysfs(&match_attr(sysfs), &format!("del {busid}"))
        .with_context(|| format!("cannot disarm USB port {busid}"))
}

/// Busids currently listed in `usbip-host/match_busid`.
///
/// The kernel writes entries as `name ` (space separated, newline at the
/// end), so split on single spaces and keep only valid busids. This rejects
/// malformed leftovers such as `1-2\n` written by a manual `echo`.
pub fn armed_busids(sysfs: &Sysfs) -> Vec<String> {
    std::fs::read_to_string(match_attr(sysfs))
        .map(|raw| {
            raw.split(' ')
                .filter(|entry| is_safe_busid(entry))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a busid is currently in `usbip-host/match_busid`.
pub fn is_armed(sysfs: &Sysfs, busid: &str) -> bool {
    armed_busids(sysfs).iter().any(|entry| entry == busid)
}

/// Bind `busid` to `usbip-host`, unbinding its current driver first.
///
/// When `auto_authorize` is enabled, an unauthorized device is authorized only
/// after `usbip-host` owns it, so the generic USB driver never configures it.
pub fn bind(
    sysfs: &Sysfs,
    busid: &str,
    allow_modprobe: bool,
    auto_authorize: bool,
) -> Result<BindInfo> {
    let _guard = export_lock();
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    let dev = sysfs
        .find(busid)?
        .with_context(|| format!("USB device {busid} not found"))?;

    if dev.is_virtual() {
        bail!("refusing to export virtual device {busid}");
    }
    if dev.device.b_device_class == 0x09 {
        bail!("refusing to export the hub {busid}");
    }
    if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
        if auto_authorize {
            ensure_authorized_locked(sysfs, busid)
                .with_context(|| format!("cannot authorize {busid} after binding usbip-host"))?;
        }
        return Ok(BindInfo {
            busid: busid.to_string(),
            original_driver: None,
            already_bound: true,
        });
    }

    if !sysfs.usbip_host_dir().is_dir() && !system::ensure_module("usbip-host", allow_modprobe)? {
        bail!(
            "kernel driver usbip-host is not available; install the `usbip` kernel modules \
             and run `modprobe usbip-host`"
        );
    }
    if !sysfs.usbip_host_dir().is_dir() {
        bail!(
            "{} is missing after loading usbip-host",
            sysfs.usbip_host_dir().display()
        );
    }

    let original_driver = dev.driver.clone();
    if let Some(driver) = &original_driver {
        let unbind = sysfs.driver_dir(driver).join("unbind");
        system::write_sysfs(&unbind, busid)
            .with_context(|| format!("cannot unbind {busid} from driver {driver}"))?;
        // Stop waiting immediately if the device was unplugged; otherwise a
        // vanished device would stall the monitor for the full timeout and
        // delay claim attempts on other ports.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut released = false;
        loop {
            match sysfs.find(busid) {
                Ok(Some(d)) if d.driver.is_none() => {
                    released = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !released {
            if sysfs.find(busid).ok().flatten().is_none() {
                bail!("USB device {busid} disappeared while being claimed");
            }
            bail!("timed out waiting for {busid} to be released by driver {driver}");
        }
    }

    // The stub driver only claims busids listed in match_busid.
    let match_attr = sysfs.usbip_host_dir().join("match_busid");
    if let Err(err) = system::write_sysfs(&match_attr, &format!("add {busid}")) {
        restore_with_probe(sysfs, busid);
        return Err(err).with_context(|| format!("cannot add {busid} to usbip-host match table"));
    }

    let bind_path = sysfs.usbip_host_dir().join("bind");
    if let Err(err) = system::write_sysfs(&bind_path, busid) {
        // Try hard to leave the machine in a usable state.
        force_release(sysfs, busid);
        return Err(err).with_context(|| {
            format!(
                "cannot bind {busid} to usbip-host; is the device still in use? \
                 (device was restored to its previous driver)"
            )
        });
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exported = false;
    let mut disappeared = false;
    loop {
        match sysfs.find(busid) {
            Ok(Some(d)) if d.is_exported() && d.usbip_status.is_some() => {
                exported = true;
                break;
            }
            Ok(None) => {
                disappeared = true;
                break;
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !exported {
        if disappeared {
            // Keep the pre-armed match entry for the next enumeration of this
            // port; there is nothing to release right now.
            bail!("USB device {busid} disappeared before it could be exported");
        }
        let now = sysfs.find(busid).ok().flatten();
        force_release(sysfs, busid);
        bail!(
            "usbip-host did not expose {busid} (driver now: {:?})",
            now.and_then(|d| d.driver)
        );
    }

    if auto_authorize {
        if let Err(err) = ensure_authorized_locked(sysfs, busid) {
            force_release(sysfs, busid);
            return Err(err)
                .with_context(|| format!("cannot authorize {busid} after binding usbip-host"));
        }
    }

    tracing::info!(busid, previous_driver = ?original_driver, "device exported");
    Ok(BindInfo {
        busid: busid.to_string(),
        original_driver,
        already_bound: false,
    })
}

/// Authorize a device that is already owned by `usbip-host`.
///
/// USBGuard can keep ADB-capable Android devices unauthorized so the generic
/// USB driver never configures them before the handoff. Once `usbip-host`
/// owns the device, USBGuard (or the kernel `authorized` attribute) must allow
/// it or the remote side sees an unusable device. If the USBGuard CLI is
/// present, prefer it so the daemon's policy state matches; otherwise fall
/// back to writing sysfs `authorized=1`.
pub fn ensure_authorized(sysfs: &Sysfs, busid: &str) -> Result<()> {
    let _guard = export_lock();
    ensure_authorized_locked(sysfs, busid)
}

fn ensure_authorized_locked(sysfs: &Sysfs, busid: &str) -> Result<()> {
    ensure_authorized_inner(sysfs, busid, true)
}

fn ensure_authorized_inner(sysfs: &Sysfs, busid: &str, use_usbguard_cli: bool) -> Result<()> {
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    let Some(dev) = sysfs.find(busid)? else {
        bail!("USB device {busid} not found");
    };
    if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) {
        bail!("refusing to authorize {busid}: not bound to usbip-host");
    }
    if dev.authorized != Some(false) {
        return Ok(());
    }

    tracing::info!(
        busid,
        "device is unauthorized after usbip-host bind; authorizing"
    );
    if use_usbguard_cli
        && try_usbguard_allow(busid)
        && wait_until(Duration::from_millis(500), || is_authorized(sysfs, busid))
    {
        tracing::info!(busid, "device authorized via USBGuard");
        return Ok(());
    }

    system::write_sysfs(&sysfs.device_dir(busid).join("authorized"), "1")
        .with_context(|| format!("cannot write authorized=1 for USB device {busid}"))?;
    if !wait_until(Duration::from_secs(2), || is_authorized(sysfs, busid)) {
        match sysfs.find(busid)? {
            Some(_) => bail!(
                "USB device {busid} is still unauthorized after writing authorized=1 \
                 (check USBGuard policy)"
            ),
            None => bail!("USB device {busid} disappeared while being authorized"),
        }
    }
    tracing::info!(busid, "device authorized after usbip-host bind");
    Ok(())
}

fn is_authorized(sysfs: &Sysfs, busid: &str) -> bool {
    matches!(sysfs.find(busid), Ok(Some(dev)) if dev.authorized == Some(true))
}

fn try_usbguard_allow(busid: &str) -> bool {
    let rule = format!("via-port \"{busid}\"");
    let mut child = match Command::new("usbguard")
        .args(["allow-device", &rule])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::debug!(
                busid,
                error = %err,
                "usbguard CLI is not available; using sysfs authorization"
            );
            return false;
        }
    };

    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return true;
                }
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                tracing::debug!(
                    busid,
                    %status,
                    stderr = %stderr.trim(),
                    "usbguard allow-device failed; using sysfs authorization"
                );
                return false;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::warn!(
                        busid,
                        "usbguard allow-device timed out; using sysfs authorization"
                    );
                    return false;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::debug!(
                    busid,
                    error = %err,
                    "cannot wait for usbguard allow-device; using sysfs authorization"
                );
                return false;
            }
        }
    }
}

/// Unbind a device from `usbip-host` and let the USB core probe its normal
/// drivers again.
pub fn unbind(
    sysfs: &Sysfs,
    busid: &str,
    _original_driver: Option<&str>,
) -> Result<Option<String>> {
    let _guard = export_lock();
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    let Some(dev) = sysfs.find(busid)? else {
        return Ok(None);
    };

    if dev.is_virtual() {
        bail!("refusing to touch virtual device {busid}");
    }
    if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) {
        return Ok(dev.driver);
    }

    // Ask the kernel to stop the USB/IP session before unbinding.
    if dev.usbip_status == Some(SDEV_ST_USED) {
        let attr = sysfs.device_dir(busid).join("usbip_sockfd");
        let _ = system::write_sysfs(&attr, "-1");
        wait_until(Duration::from_secs(2), || {
            sysfs
                .find(busid)
                .ok()
                .flatten()
                .and_then(|d| d.usbip_status)
                .map(|s| s != SDEV_ST_USED)
                .unwrap_or(true)
        });
    }

    let unbind_path = sysfs.usbip_host_dir().join("unbind");
    system::write_sysfs(&unbind_path, busid)
        .with_context(|| format!("cannot unbind {busid} from usbip-host"))?;

    // If the driver is still attached, the unbind did not take effect. Do not
    // touch the match table in that case: deleting a bound entry leaves the
    // stub driver with a device it cannot clean up.
    if let Some(dev) = sysfs.find(busid)? {
        if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
            bail!("{busid} is still bound to usbip-host after unbind; match table left untouched");
        }
    }

    // Remove it from the match table, then trigger a normal reprobe.
    let match_attr = sysfs.usbip_host_dir().join("match_busid");
    let _ = system::write_sysfs(&match_attr, &format!("del {busid}"));

    // `rebind` dereferences the stub's cached `udev` pointer, which is only
    // valid while the device is present. On a replug during the unbind the
    // device is gone and the entry is cleared when it comes back.
    if sysfs.find(busid)?.is_some() {
        let rebind = sysfs.usbip_host_dir().join("rebind");
        if system::write_sysfs(&rebind, busid).is_err() {
            restore_with_probe(sysfs, busid);
        }
    }

    wait_until(Duration::from_secs(3), || match sysfs.find(busid) {
        Ok(Some(d)) => d.driver.is_some(),
        // The device was unplugged while its driver was being restored.
        Ok(None) => true,
        Err(_) => false,
    });

    let driver = sysfs.find(busid)?.and_then(|d| d.driver);
    tracing::info!(busid, driver = ?driver, "device released");
    Ok(driver)
}

/// Best-effort recovery: release usbip-host (if bound), clear the match table
/// and ask the USB core to probe a driver. Never delete a match entry while
/// the stub driver still owns the device: the kernel requires `del` only
/// after unbind (a bound entry becomes REMOV and later unbind hits a BUG).
fn force_release(sysfs: &Sysfs, busid: &str) {
    let dev = sysfs.find(busid).ok().flatten();
    if let Some(dev) = &dev {
        if dev.is_virtual() {
            return;
        }
        if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) {
            let _ = system::write_sysfs(
                &sysfs.usbip_host_dir().join("match_busid"),
                &format!("del {busid}"),
            );
            restore_with_probe(sysfs, busid);
            return;
        }
        if dev.usbip_status == Some(SDEV_ST_USED) {
            let _ = system::write_sysfs(&sysfs.device_dir(busid).join("usbip_sockfd"), "-1");
            let _ = wait_until(Duration::from_secs(1), || {
                sysfs
                    .find(busid)
                    .ok()
                    .flatten()
                    .map(|d| d.usbip_status != Some(SDEV_ST_USED))
                    .unwrap_or(true)
            });
        }
        let _ = system::write_sysfs(&sysfs.usbip_host_dir().join("unbind"), busid);
        let still_bound = sysfs
            .find(busid)
            .ok()
            .flatten()
            .map(|d| d.driver.as_deref() == Some(USBIP_HOST_DRIVER))
            .unwrap_or(false);
        if still_bound {
            tracing::warn!(
                busid,
                "usbip-host still owns device after recovery unbind; leaving match entry"
            );
            return;
        }
    }
    let _ = system::write_sysfs(
        &sysfs.usbip_host_dir().join("match_busid"),
        &format!("del {busid}"),
    );
    restore_with_probe(sysfs, busid);
}

fn restore_with_probe(sysfs: &Sysfs, busid: &str) {
    let probe = sysfs.drivers_probe();
    if let Err(err) = system::write_sysfs(&probe, busid) {
        tracing::warn!(busid, error = %err, "could not reprobe device");
    }
}

pub fn is_busy(dev: &LocalDevice) -> bool {
    dev.usbip_status == Some(SDEV_ST_USED)
}

/// Expose the busy status code so the server can answer correctly.
pub fn busy_status() -> u32 {
    ST_DEV_BUSY
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_match(root: &std::path::Path, contents: &str) -> Sysfs {
        let dir = root.join("bus/usb/drivers/usbip-host");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("match_busid"), contents).unwrap();
        Sysfs::with_root(root)
    }

    #[test]
    fn match_table_entries_are_parsed_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_match(tmp.path(), "1-1 1-3 \n");
        assert_eq!(armed_busids(&sysfs), ["1-1", "1-3"]);
        assert!(is_armed(&sysfs, "1-3"));
        assert!(!is_armed(&sysfs, "1-30"));
    }

    #[test]
    fn bind_rejects_virtual_vhci_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vhci_hcd");
        let dev = root.join("bus/usb/devices/3-1");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("idVendor"), "0627\n").unwrap();
        std::fs::write(dev.join("idProduct"), "0001\n").unwrap();
        let sysfs = Sysfs::with_root(&root);
        let err = bind(&sysfs, "3-1", false, true).unwrap_err();
        assert!(format!("{err:#}").contains("virtual"));
    }

    #[test]
    fn force_release_never_deletes_match_entry_while_still_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let host = root.join("bus/usb/drivers/usbip-host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("match_busid"), "1-2 \n").unwrap();
        std::fs::write(host.join("unbind"), "").unwrap();
        let dev = root.join("bus/usb/devices/1-2");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("idVendor"), "046d\n").unwrap();
        std::fs::write(dev.join("idProduct"), "c52b\n").unwrap();
        let drivers = root.join("bus/usb/drivers");
        std::os::unix::fs::symlink(&host, dev.join("driver")).unwrap();
        std::fs::create_dir_all(&drivers).unwrap();
        let sysfs = Sysfs::with_root(root);
        force_release(&sysfs, "1-2");
        // The fake unbind does not change the driver symlink, so the fresh
        // sysfs check still sees usbip-host and must leave the table alone.
        assert!(is_armed(&sysfs, "1-2"));
    }

    #[test]
    fn malformed_match_entries_are_ignored() {
        // A manual `echo` writes "add 1-2\n"; the kernel stores "1-2\n" which
        // never matches a real busid, so it must not count as armed.
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_match(tmp.path(), "1-2\n \n");
        assert!(armed_busids(&sysfs).is_empty());
        assert!(!is_armed(&sysfs, "1-2"));
    }

    fn fake_bound_device(root: &std::path::Path, authorized: Option<&str>) -> Sysfs {
        let host = root.join("bus/usb/drivers/usbip-host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("match_busid"), "1-2 \n").unwrap();
        let dev = root.join("bus/usb/devices/1-2");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("idVendor"), "04e8\n").unwrap();
        std::fs::write(dev.join("idProduct"), "6860\n").unwrap();
        if let Some(value) = authorized {
            std::fs::write(dev.join("authorized"), value).unwrap();
        }
        std::os::unix::fs::symlink(&host, dev.join("driver")).unwrap();
        Sysfs::with_root(root)
    }

    #[test]
    fn authorizes_unauthorized_device_after_bind() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_bound_device(tmp.path(), Some("0\n"));
        ensure_authorized_inner(&sysfs, "1-2", false).unwrap();
        let value =
            std::fs::read_to_string(tmp.path().join("bus/usb/devices/1-2/authorized")).unwrap();
        assert_eq!(value.trim(), "1");
    }

    #[test]
    fn refuses_to_authorize_device_not_owned_by_usbip_host() {
        let tmp = tempfile::tempdir().unwrap();
        let dev = tmp.path().join("bus/usb/devices/1-2");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("idVendor"), "04e8\n").unwrap();
        std::fs::write(dev.join("idProduct"), "6860\n").unwrap();
        std::fs::write(dev.join("authorized"), "0\n").unwrap();
        let sysfs = Sysfs::with_root(tmp.path());
        let err = ensure_authorized_inner(&sysfs, "1-2", false).unwrap_err();
        assert!(format!("{err:#}").contains("not bound to usbip-host"));
        assert_eq!(
            std::fs::read_to_string(dev.join("authorized")).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn already_authorized_device_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_bound_device(tmp.path(), Some("1\n"));
        ensure_authorized_inner(&sysfs, "1-2", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("bus/usb/devices/1-2/authorized")).unwrap(),
            "1\n"
        );
    }

    #[test]
    fn auto_authorize_can_be_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_bound_device(tmp.path(), Some("0\n"));
        let info = bind(&sysfs, "1-2", false, false).unwrap();
        assert!(info.already_bound);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("bus/usb/devices/1-2/authorized")).unwrap(),
            "0\n"
        );
    }
}
