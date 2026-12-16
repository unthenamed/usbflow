//! Linux `vhci-hcd` sysfs driver: the client side of USB/IP.
//!
//! After the userspace handshake, usbflow writes the TCP socket fd into
//! `<vhci>/attach`. From that moment the kernel owns the connection and
//! creates a virtual USB device that looks native to the rest of the system.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use usbip_proto::{
    UsbDevice, USB_SPEED_HIGH, USB_SPEED_SUPER, USB_SPEED_SUPER_PLUS, USB_SPEED_WIRELESS,
};

use crate::system;

pub const VDEV_ST_NULL: u32 = 4;
pub const VDEV_ST_NOTASSIGNED: u32 = 5;
pub const VDEV_ST_USED: u32 = 6;
pub const VDEV_ST_ERROR: u32 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VhciPort {
    pub hub: String,
    pub port: u32,
    pub status: u32,
    /// USB speed enum.
    pub speed: u32,
    pub devid: u32,
    pub sockfd: u32,
    pub busid: String,
}

impl VhciPort {
    pub fn is_free(&self) -> bool {
        self.status == VDEV_ST_NULL
    }

    pub fn is_used(&self) -> bool {
        self.status == VDEV_ST_USED
    }

    pub fn status_name(&self) -> &'static str {
        match self.status {
            VDEV_ST_NULL => "free",
            VDEV_ST_NOTASSIGNED => "attaching",
            VDEV_ST_USED => "attached",
            VDEV_ST_ERROR => "error",
            _ => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Vhci {
    base: PathBuf,
}

impl Vhci {
    /// Find an existing `vhci_hcd` platform device under `<sys>/devices/platform`.
    pub fn locate(sys_root: &Path) -> Result<Option<Self>> {
        let platform = sys_root.join("devices/platform");
        let entries = match fs::read_dir(&platform) {
            Ok(entries) => entries,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read {}", platform.display()))
            }
        };
        let mut bases: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("vhci_hcd."))
            .map(|e| e.path())
            .collect();
        bases.sort();
        for base in bases {
            if base.join("status").is_file() {
                return Ok(Some(Self { base }));
            }
        }
        Ok(None)
    }

    /// Locate vhci-hcd, loading the module if allowed.
    pub fn ensure(sys_root: &Path, allow_modprobe: bool) -> Result<Self> {
        if let Some(vhci) = Self::locate(sys_root)? {
            return Ok(vhci);
        }
        if !system::ensure_module("vhci-hcd", allow_modprobe)? {
            bail!(
                "vhci-hcd is not available; install the `usbip` kernel modules and run \
                 `modprobe vhci-hcd`"
            );
        }
        // The platform device may take a moment to appear.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(vhci) = Self::locate(sys_root)? {
                return Ok(vhci);
            }
            if Instant::now() >= deadline {
                bail!("vhci-hcd loaded but no /sys/devices/platform/vhci_hcd.* appeared");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn attach_path(&self) -> PathBuf {
        self.base.join("attach")
    }

    pub fn detach_path(&self) -> PathBuf {
        self.base.join("detach")
    }

    /// Parse the `status` attributes of all vhci controllers.
    pub fn ports(&self) -> Result<Vec<VhciPort>> {
        let mut all = Vec::new();
        all.extend(parse_status_file(&self.base.join("status"))?);
        // Additional controllers expose `status.1`, `status.2`, ...
        for idx in 1..16 {
            let path = self.base.join(format!("status.{idx}"));
            if !path.is_file() {
                break;
            }
            all.extend(parse_status_file(&path)?);
        }
        all.sort_by_key(|p| p.port);
        Ok(all)
    }

    /// Find a free port suitable for the given USB speed.
    pub fn free_port(&self, speed: u32) -> Result<Option<VhciPort>> {
        let want_super = matches!(speed, USB_SPEED_SUPER | USB_SPEED_SUPER_PLUS);
        let ports = self.ports()?;
        Ok(ports
            .into_iter()
            .find(|p| p.is_free() && (p.hub == "ss") == want_super))
    }

    /// Attach an already-negotiated USB/IP socket to a vhci port.
    pub fn attach(&self, port: u32, sockfd: i32, device: &UsbDevice) -> Result<()> {
        // vhci-hcd rejects USB_SPEED_SUPER_PLUS (Linux 6.1), so attach such a
        // device as super-speed; it still enumerates.
        let speed = match device.speed {
            USB_SPEED_SUPER_PLUS => USB_SPEED_SUPER,
            other => other,
        };
        let attach = self.attach_path();

        // Linux <= 6.6 format: port sockfd devid speed.
        let devid_form = format!("{port} {sockfd} {} {speed}\n", device.devid());
        let first = system::write_sysfs(&attach, &devid_form);
        if first.is_ok() {
            tracing::info!(
                port,
                busid = %device.busid,
                devid = device.devid(),
                speed,
                "attached to vhci"
            );
            return Ok(());
        }

        // Newer kernels accept the busid instead of the numeric devid.
        let busid_form = format!("{port} {sockfd} {} {speed}\n", device.busid);
        if system::write_sysfs(&attach, &busid_form).is_ok() {
            tracing::info!(port, busid = %device.busid, speed, "attached to vhci");
            return Ok(());
        }

        Err(first.unwrap_err()).with_context(|| {
            format!(
                "cannot attach {busid} to vhci port {port}; is the port already used?",
                busid = device.busid
            )
        })
    }

    pub fn detach(&self, port: u32) -> Result<()> {
        let port_info = self.ports()?.into_iter().find(|p| p.port == port);
        match &port_info {
            Some(p) if p.is_free() => {
                bail!("vhci port {port} is already free");
            }
            None => bail!("vhci port {port} does not exist"),
            _ => {}
        }
        system::write_sysfs(&self.detach_path(), &format!("{port}\n"))
            .with_context(|| format!("cannot detach vhci port {port}"))?;
        tracing::info!(port, "detached from vhci");
        Ok(())
    }
}

pub fn parse_status(text: &str) -> Result<Vec<VhciPort>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() == Some(&"hub") {
            continue;
        }
        if fields.len() < 7 {
            bail!("malformed vhci status line: {line:?}");
        }
        let port: u32 = fields[1]
            .parse()
            .with_context(|| format!("bad port in {line:?}"))?;
        let status: u32 = fields[2]
            .parse()
            .with_context(|| format!("bad status in {line:?}"))?;
        let speed: u32 = fields[3].parse().unwrap_or(0);
        let devid = u32::from_str_radix(fields[4], 16).unwrap_or(0);
        let sockfd: u32 = fields[5].parse().unwrap_or(0);
        out.push(VhciPort {
            hub: fields[0].to_string(),
            port,
            status,
            speed,
            devid,
            sockfd,
            busid: fields[6].to_string(),
        });
    }
    Ok(out)
}

fn parse_status_file(path: &Path) -> Result<Vec<VhciPort>> {
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse_status(&text)
}

/// Map an attach speed back to the closest reportable speed.
pub fn attach_speed(speed: u32) -> u32 {
    match speed {
        USB_SPEED_SUPER_PLUS => USB_SPEED_SUPER,
        USB_SPEED_WIRELESS => USB_SPEED_HIGH,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
hub port sta spd dev      sockfd local_busid
hs  0000 004 000 00000000 000000 0-0
hs  0001 006 003 00010002 000012 1-2
hs  0002 004 000 00000000 000000 0-0
ss  0008 004 000 00000000 000000 0-0
ss  0009 006 005 00010003 000013 2-1
";

    #[test]
    fn parses_hs_and_ss_ports() {
        let ports = parse_status(SAMPLE).unwrap();
        assert_eq!(ports.len(), 5);
        assert_eq!(ports[1].port, 1);
        assert!(ports[1].is_used());
        assert_eq!(ports[1].devid, 0x0001_0002);
        assert_eq!(ports[1].sockfd, 12);
        assert_eq!(ports[1].busid, "1-2");
        assert!(ports[0].is_free());
        assert_eq!(ports[3].hub, "ss");
    }

    #[test]
    fn malformed_status_is_rejected() {
        assert!(parse_status("hs 0 4").is_err());
    }
}
