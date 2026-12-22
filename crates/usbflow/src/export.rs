//! Bind/unbind a USB device to/from the kernel `usbip-host` stub driver.
//!
//! The kernel stub does the actual USB/IP data plane; this module only drives
//! the sysfs control files. The sequence mirrors the reference `usbip` tool:
//!
//! bind:
//!   echo "<busid>" > /sys/bus/usb/drivers/<current>/unbind
//!   echo "add <busid>" > /sys/bus/usb/drivers/usbip-host/match_busid
//!   echo "<busid>" > /sys/bus/usb/drivers/usbip-host/bind
//!
//! unbind:
//!   echo "-1" > <device>/usbip_sockfd        (stop an active session)
//!   echo "<busid>" > /sys/bus/usb/drivers/usbip-host/unbind
//!   echo "del <busid>" > .../usbip-host/match_busid
//!   echo "<busid>" > .../usbip-host/rebind   (reprobe normal drivers)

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

fn match_attr(sysfs: &Sysfs) -> std::path::PathBuf {
    sysfs.usbip_host_dir().join("match_busid")
}

/// Register a busid as a port the stub driver may claim, even while the port
/// is empty. The kernel keeps this entry until `disarm`, so a device that
/// appears later can be claimed without waiting for a udev-triggered bind.
pub fn arm(sysfs: &Sysfs, busid: &str) -> Result<()> {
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
pub fn bind(sysfs: &Sysfs, busid: &str, allow_modprobe: bool) -> Result<BindInfo> {
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    let dev = sysfs
        .find(busid)?
        .with_context(|| format!("USB device {busid} not found"))?;

    if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
        return Ok(BindInfo {
            busid: busid.to_string(),
            original_driver: None,
            already_bound: true,
        });
    }
    if dev.device.b_device_class == 0x09 {
        bail!("refusing to export the hub {busid}");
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

    tracing::info!(busid, previous_driver = ?original_driver, "device exported");
    Ok(BindInfo {
        busid: busid.to_string(),
        original_driver,
        already_bound: false,
    })
}

/// Unbind a device from `usbip-host` and let the USB core probe its normal
/// drivers again.
pub fn unbind(
    sysfs: &Sysfs,
    busid: &str,
    _original_driver: Option<&str>,
) -> Result<Option<String>> {
    if !is_safe_busid(busid) {
        bail!("invalid busid {busid:?}");
    }
    let Some(dev) = sysfs.find(busid)? else {
        return Ok(None);
    };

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
/// and ask the USB core to probe a driver.
fn force_release(sysfs: &Sysfs, busid: &str) {
    let dev = sysfs.find(busid).ok().flatten();
    if dev.as_ref().map(|d| d.is_exported()).unwrap_or(false) {
        let _ = system::write_sysfs(&sysfs.usbip_host_dir().join("unbind"), busid);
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
    fn malformed_match_entries_are_ignored() {
        // A manual `echo` writes "add 1-2\n"; the kernel stores "1-2\n" which
        // never matches a real busid, so it must not count as armed.
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = fake_match(tmp.path(), "1-2\n \n");
        assert!(armed_busids(&sysfs).is_empty());
        assert!(!is_armed(&sysfs, "1-2"));
    }
}
