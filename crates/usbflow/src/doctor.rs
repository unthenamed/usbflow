//! Environment checks with actionable hints.

use std::net::TcpListener;

use crate::config::Config;
use crate::sysfs::Sysfs;
use crate::system;
use crate::vhci::Vhci;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub level: Level,
    pub name: &'static str,
    pub detail: String,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Ok,
            name,
            detail: detail.into(),
        }
    }
    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Warn,
            name,
            detail: detail.into(),
        }
    }
    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Fail,
            name,
            detail: detail.into(),
        }
    }
}

pub fn run_checks(cfg: Option<&Config>) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(if system::sysfs_available() {
        Check::ok("sysfs", "/sys/bus/usb/devices is present")
    } else {
        Check::fail(
            "sysfs",
            "/sys/bus/usb/devices is missing (container without /sys?)",
        )
    });
    checks.push(if system::is_root() {
        Check::ok("privileges", "running as root")
    } else {
        Check::fail(
            "privileges",
            "not root: binding devices and vhci attach need uid 0",
        )
    });
    checks.push(Check::ok("kernel", system::kernel_release()));

    let sysfs = Sysfs::new();
    checks.push(if sysfs.usbip_host_dir().is_dir() {
        Check::ok("usbip-host", "kernel stub driver is available")
    } else {
        Check::fail(
            "usbip-host",
            "missing: install/load the kernel usbip modules and run `modprobe usbip-host` (CLI package `usbip` is not required)",
        )
    });
    checks.push(match Vhci::locate(sysfs.root()) {
        Ok(Some(vhci)) => Check::ok(
            "vhci-hcd",
            format!("virtual host controller at {}", vhci.base().display()),
        ),
        Ok(None) => Check::warn(
            "vhci-hcd",
            "not loaded yet (the client loads it on demand with `modprobe vhci-hcd`)",
        ),
        Err(err) => Check::warn("vhci-hcd", format!("cannot inspect: {err}")),
    });

    match sysfs.devices() {
        Ok(devices) => checks.push(Check::ok(
            "usb devices",
            format!(
                "{} physical device(s) visible (hubs excluded)",
                devices
                    .iter()
                    .filter(|d| d.device.b_device_class != 0x09)
                    .count()
            ),
        )),
        Err(err) => checks.push(Check::fail("usb devices", format!("{err}"))),
    }

    if let Some(cfg) = cfg {
        checks.push(if cfg.allow.is_empty() {
            Check::fail("ACL", "`allow` is empty; nothing can be exported")
        } else {
            Check::ok("ACL", format!("allow={:?} deny={:?}", cfg.allow, cfg.deny))
        });

        match cfg.listen_addr() {
            Ok(addr) => match TcpListener::bind(addr) {
                Ok(listener) => {
                    drop(listener);
                    checks.push(Check::ok("listen", format!("{addr} is available")));
                }
                Err(err) => checks.push(Check::warn(
                    "listen",
                    format!("{addr} cannot be bound right now ({err}); already running?"),
                )),
            },
            Err(err) => checks.push(Check::fail("listen", format!("{err}"))),
        }
    }

    checks
}

pub fn failed(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.level == Level::Fail)
}
