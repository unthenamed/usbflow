//! Read-only access to Linux USB sysfs (`/sys/bus/usb`).
//!
//! Everything here is deliberately root-agnostic: a [`Sysfs`] can point at a
//! fake tree, which is what the unit tests do.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use usbip_proto::{
    UsbDevice, UsbInterface, SDEV_ST_AVAILABLE, SDEV_ST_ERROR, SDEV_ST_USED, USB_SPEED_FULL,
    USB_SPEED_HIGH, USB_SPEED_LOW, USB_SPEED_SUPER, USB_SPEED_SUPER_PLUS, USB_SPEED_UNKNOWN,
};

use crate::system;

/// USB/IP driver name.
pub const USBIP_HOST_DRIVER: &str = "usbip-host";

#[derive(Debug, Clone)]
pub struct Sysfs {
    root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LocalDevice {
    pub device: UsbDevice,
    pub interfaces: Vec<UsbInterface>,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub driver: Option<String>,
    /// Kernel authorization state (`authorized`), normally 1. FlowGuard keeps
    /// matched devices at 0 so their interfaces are not configured before
    /// `usbip-host` claims them.
    pub authorized: Option<bool>,
    /// Value of `usbip_status` when the device is bound to `usbip-host`.
    pub usbip_status: Option<u8>,
    pub syspath: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub busid: String,
    pub vid_pid: String,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub speed: String,
    pub driver: Option<String>,
    pub usbip_status: Option<String>,
    pub exported: bool,
    pub in_use: bool,
    pub path: String,
    pub interfaces: Vec<InterfaceView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InterfaceView {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// A physical USB port exposed by a root hub. Empty ports matter for the node
/// UI: the user can arm a port before plugging anything into it.
#[derive(Debug, Clone, Serialize)]
pub struct PhysicalPort {
    pub busid: String,
    pub label: String,
    pub root_hub: u32,
    pub occupied: bool,
}

impl LocalDevice {
    pub fn is_exported(&self) -> bool {
        self.driver.as_deref() == Some(USBIP_HOST_DRIVER)
    }

    /// A device is in use when the kernel reports `SDEV_ST_USED`.
    pub fn is_in_use(&self) -> bool {
        self.usbip_status == Some(SDEV_ST_USED)
    }

    pub fn vid_pid(&self) -> String {
        self.device.vid_pid()
    }

    /// Devices on a virtual host controller must never be re-exported; that
    /// would create a forwarding loop.
    pub fn is_virtual(&self) -> bool {
        self.syspath.to_string_lossy().contains("vhci_hcd")
    }

    pub fn status_name(&self) -> &'static str {
        match self.usbip_status {
            Some(SDEV_ST_AVAILABLE) => "available",
            Some(SDEV_ST_USED) => "in-use",
            Some(SDEV_ST_ERROR) => "error",
            Some(_) => "unknown",
            None => "not-exported",
        }
    }

    pub fn view(&self) -> DeviceView {
        DeviceView {
            busid: self.device.busid.clone(),
            vid_pid: self.vid_pid(),
            product: self.product.clone(),
            manufacturer: self.manufacturer.clone(),
            serial: self.serial.clone(),
            speed: self.device.speed_name().to_string(),
            driver: self.driver.clone(),
            usbip_status: self.usbip_status.map(|_| self.status_name().to_string()),
            exported: self.is_exported(),
            in_use: self.is_in_use(),
            path: self.device.path.clone(),
            interfaces: self
                .interfaces
                .iter()
                .map(|i| InterfaceView {
                    class: i.class,
                    subclass: i.subclass,
                    protocol: i.protocol,
                })
                .collect(),
        }
    }
}

impl Default for Sysfs {
    fn default() -> Self {
        Self::new()
    }
}

impl Sysfs {
    pub fn new() -> Self {
        Self::with_root("/sys")
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn usb_devices_dir(&self) -> PathBuf {
        self.root.join("bus/usb/devices")
    }

    pub fn device_dir(&self, busid: &str) -> PathBuf {
        self.usb_devices_dir().join(busid)
    }

    pub fn usbip_host_dir(&self) -> PathBuf {
        self.root.join("bus/usb/drivers").join(USBIP_HOST_DRIVER)
    }

    pub fn driver_dir(&self, driver: &str) -> PathBuf {
        self.root.join("bus/usb/drivers").join(driver)
    }

    pub fn controller_dir(&self, busnum: u32) -> PathBuf {
        self.usb_devices_dir().join(format!("usb{busnum}"))
    }

    pub fn drivers_probe(&self) -> PathBuf {
        self.root.join("bus/usb/drivers_probe")
    }

    /// Read a controller root hub's default authorization state.
    pub fn authorized_default(&self, busnum: u32) -> Option<bool> {
        self.dec_attr(&self.controller_dir(busnum), "authorized_default")
            .map(|value| value != 0)
    }

    pub fn write_authorized_default(&self, busnum: u32, authorized: bool) -> Result<()> {
        let path = self.controller_dir(busnum).join("authorized_default");
        system::write_sysfs(&path, if authorized { "1" } else { "0" })
            .with_context(|| format!("cannot set authorized_default on usb{busnum}"))
    }

    pub fn write_device_authorized(&self, busid: &str, authorized: bool) -> Result<()> {
        if !is_safe_busid(busid) {
            bail!("invalid busid {busid:?}");
        }
        let path = self.device_dir(busid).join("authorized");
        system::write_sysfs(&path, if authorized { "1" } else { "0" })
            .with_context(|| format!("cannot set authorized on USB device {busid}"))
    }

    pub fn controller_is_virtual(&self, busnum: u32) -> bool {
        fs::canonicalize(self.controller_dir(busnum))
            .map(|path| path.to_string_lossy().contains("vhci_hcd"))
            .unwrap_or(false)
    }

    /// Enumerate physical USB devices (root hubs and interfaces excluded).
    pub fn devices(&self) -> Result<Vec<LocalDevice>> {
        let dir = self.usb_devices_dir();
        let entries = fs::read_dir(&dir)
            .with_context(|| format!("cannot read {} (is sysfs mounted?)", dir.display()))?;

        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Interface entries look like `1-2:1.0`; root hubs look like
            // `usb1`. Only `bus-port[.port...]` names are real devices.
            if !name.contains('-') || name.contains(':') {
                continue;
            }
            if !entry.path().join("idVendor").is_file() {
                continue;
            }
            match self.read_device(&name) {
                Ok(Some(dev)) => out.push(dev),
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(busid = %name, error = %err, "skipping unreadable USB device");
                }
            }
        }
        out.sort_by(|a, b| natural_busid_cmp(&a.device.busid, &b.device.busid));
        Ok(out)
    }

    /// Enumerate root-hub ports, including empty ones, so a port can be armed
    /// before a device is plugged in.
    pub fn physical_ports(&self) -> Result<Vec<PhysicalPort>> {
        let dir = self.usb_devices_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => return Err(err).with_context(|| format!("cannot read {}", dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(bus) = name.strip_prefix("usb") else {
                continue;
            };
            let Ok(busnum) = bus.parse::<u32>() else {
                continue;
            };
            let syspath = match fs::canonicalize(entry.path()) {
                Ok(path) => path,
                Err(_) => continue,
            };
            if syspath.to_string_lossy().contains("vhci_hcd") {
                continue;
            }
            let iface = entry.path().join(format!("{busnum}-0:1.0"));
            let Ok(ports) = fs::read_dir(&iface) else {
                continue;
            };
            for port in ports.flatten() {
                let port_name = port.file_name().to_string_lossy().into_owned();
                let Some(suffix) = port_name.strip_prefix(&format!("usb{busnum}-port")) else {
                    continue;
                };
                if suffix.is_empty() {
                    continue;
                }
                let busid = format!("{busnum}-{suffix}");
                if !is_safe_busid(&busid) {
                    continue;
                }
                let occupied = port.path().join("device").exists();
                out.push(PhysicalPort {
                    label: format!("USB port {busid}"),
                    busid,
                    root_hub: busnum,
                    occupied,
                });
            }
        }
        out.sort_by(|a, b| natural_busid_cmp(&a.busid, &b.busid));
        out.dedup_by(|a, b| a.busid == b.busid);
        Ok(out)
    }

    pub fn find(&self, busid: &str) -> Result<Option<LocalDevice>> {
        self.read_device(busid)
    }

    fn read_device(&self, busid: &str) -> Result<Option<LocalDevice>> {
        if !is_safe_busid(busid) {
            bail!("invalid busid {busid:?}");
        }
        let dir = self.device_dir(busid);
        if !dir.join("idVendor").is_file() {
            return Ok(None);
        }

        let id_vendor =
            self.hex_attr(&dir, "idVendor")
                .with_context(|| format!("reading idVendor of {busid}"))? as u16;
        let id_product =
            self.hex_attr(&dir, "idProduct")
                .with_context(|| format!("reading idProduct of {busid}"))? as u16;
        let busnum = self.dec_attr(&dir, "busnum").unwrap_or_else(|| {
            busid
                .split('-')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        });
        let devnum = self.dec_attr(&dir, "devnum").unwrap_or(0);
        let speed = self
            .attr(&dir, "speed")
            .map(|s| sysfs_speed_to_usbip(&s))
            .unwrap_or(USB_SPEED_UNKNOWN);
        let config_value = self.hex_attr(&dir, "bConfigurationValue").unwrap_or(1) as u8;
        let mut b_num_interfaces = self.hex_attr(&dir, "bNumInterfaces").unwrap_or(0) as u8;

        let interfaces = self.read_interfaces(busid, config_value)?;
        if !interfaces.is_empty() {
            b_num_interfaces = interfaces.len().min(255) as u8;
        }

        let syspath = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let path = syspath.to_string_lossy().into_owned();

        Ok(Some(LocalDevice {
            device: UsbDevice {
                path,
                busid: busid.to_string(),
                busnum,
                devnum,
                speed,
                id_vendor,
                id_product,
                bcd_device: self.hex_attr(&dir, "bcdDevice").unwrap_or(0) as u16,
                b_device_class: self.hex_attr(&dir, "bDeviceClass").unwrap_or(0) as u8,
                b_device_subclass: self.hex_attr(&dir, "bDeviceSubClass").unwrap_or(0) as u8,
                b_device_protocol: self.hex_attr(&dir, "bDeviceProtocol").unwrap_or(0) as u8,
                b_configuration_value: config_value,
                b_num_configurations: self.hex_attr(&dir, "bNumConfigurations").unwrap_or(1) as u8,
                b_num_interfaces,
            },
            interfaces,
            product: self.trimmed_attr(&dir, "product"),
            manufacturer: self.trimmed_attr(&dir, "manufacturer"),
            serial: self.trimmed_attr(&dir, "serial"),
            driver: self.driver_of(&dir),
            authorized: self.dec_attr(&dir, "authorized").map(|value| value != 0),
            usbip_status: self
                .attr(&dir, "usbip_status")
                .and_then(|s| s.trim().parse::<u8>().ok()),
            syspath,
        }))
    }

    fn read_interfaces(&self, busid: &str, config_value: u8) -> Result<Vec<UsbInterface>> {
        let dir = self.usb_devices_dir();
        let prefix = format!("{busid}:{config_value}.");
        let mut found: Vec<(u32, UsbInterface)> = Vec::new();

        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!(dir = %dir.display(), error = %err, "cannot read interfaces");
                return Ok(Vec::new());
            }
        };

        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(idx) = name.strip_prefix(&prefix) else {
                continue;
            };
            let Ok(idx) = idx.parse::<u32>() else {
                continue;
            };
            let intf_dir = entry.path();
            if !intf_dir.is_dir() {
                continue;
            }
            found.push((
                idx,
                UsbInterface {
                    class: self.hex_attr(&intf_dir, "bInterfaceClass").unwrap_or(0) as u8,
                    subclass: self.hex_attr(&intf_dir, "bInterfaceSubClass").unwrap_or(0) as u8,
                    protocol: self.hex_attr(&intf_dir, "bInterfaceProtocol").unwrap_or(0) as u8,
                },
            ));
        }
        found.sort_by_key(|(idx, _)| *idx);
        Ok(found.into_iter().map(|(_, intf)| intf).collect())
    }

    fn driver_of(&self, dir: &Path) -> Option<String> {
        let link = fs::read_link(dir.join("driver")).ok()?;
        link.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }

    fn attr(&self, dir: &Path, name: &str) -> Option<String> {
        fs::read_to_string(dir.join(name)).ok()
    }

    fn trimmed_attr(&self, dir: &Path, name: &str) -> Option<String> {
        self.attr(dir, name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn hex_attr(&self, dir: &Path, name: &str) -> Option<u32> {
        let raw = self.attr(dir, name)?;
        let raw = raw.trim().trim_start_matches("0x");
        u32::from_str_radix(raw, 16).ok()
    }

    fn dec_attr(&self, dir: &Path, name: &str) -> Option<u32> {
        self.attr(dir, name)?.trim().parse().ok()
    }
}

/// Map the numeric `speed` sysfs attribute (Mbit/s) to `enum usb_device_speed`.
pub fn sysfs_speed_to_usbip(raw: &str) -> u32 {
    match raw.trim() {
        "1.5" => USB_SPEED_LOW,
        "12" => USB_SPEED_FULL,
        "480" => USB_SPEED_HIGH,
        "5000" => USB_SPEED_SUPER,
        // vhci-hcd (Linux 6.1) does not accept SUPER_PLUS in its attach
        // attribute, but the device descriptor can still report it.
        "10000" | "20000" => USB_SPEED_SUPER_PLUS,
        _ => USB_SPEED_UNKNOWN,
    }
}

/// Controller (root hub) number encoded in the first part of a busid.
pub fn controller_number(busid: &str) -> Option<u32> {
    busid.split('-').next()?.parse().ok()
}

/// Busids are sysfs directory names; never allow path traversal.
pub fn is_safe_busid(busid: &str) -> bool {
    !busid.is_empty()
        && busid.len() < usbip_proto::SYSFS_BUS_ID_SIZE
        && busid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        && busid.contains('-')
}

fn natural_busid_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(s: &str) -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter_map(|p| p.parse().ok())
            .collect()
    }
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, name: &str, value: &str) {
        fs::write(dir.join(name), value).unwrap();
    }

    #[test]
    fn reads_a_fake_usb_device() {
        let root = tempfile::tempdir().unwrap();
        let dev = root.path().join("bus/usb/devices/1-2");
        let intf0 = root.path().join("bus/usb/devices/1-2:1.0");
        let intf1 = root.path().join("bus/usb/devices/1-2:1.1");
        fs::create_dir_all(&dev).unwrap();
        fs::create_dir_all(&intf0).unwrap();
        fs::create_dir_all(&intf1).unwrap();
        write(&dev, "idVendor", "046d\n");
        write(&dev, "idProduct", "c52b\n");
        write(&dev, "busnum", "1\n");
        write(&dev, "devnum", "7\n");
        write(&dev, "speed", "480\n");
        write(&dev, "bcdDevice", "1201\n");
        write(&dev, "bDeviceClass", "00\n");
        write(&dev, "bDeviceSubClass", "00\n");
        write(&dev, "bDeviceProtocol", "00\n");
        write(&dev, "bConfigurationValue", "01\n");
        write(&dev, "bNumConfigurations", "01\n");
        write(&dev, "bNumInterfaces", "02\n");
        write(&dev, "product", "Unifying Receiver\n");
        write(&dev, "manufacturer", "Logitech\n");
        write(&dev, "usbip_status", "1\n");
        write(&dev, "authorized", "0\n");
        write(&intf0, "bInterfaceClass", "03\n");
        write(&intf0, "bInterfaceSubClass", "01\n");
        write(&intf0, "bInterfaceProtocol", "01\n");
        write(&intf1, "bInterfaceClass", "03\n");
        write(&intf1, "bInterfaceSubClass", "00\n");
        write(&intf1, "bInterfaceProtocol", "00\n");

        let sysfs = Sysfs::with_root(root.path());
        let devices = sysfs.devices().unwrap();
        assert_eq!(devices.len(), 1);
        let d = &devices[0];
        assert_eq!(d.device.busid, "1-2");
        assert_eq!(d.device.vid_pid(), "046d:c52b");
        assert_eq!(d.device.speed, USB_SPEED_HIGH);
        assert_eq!(d.device.busnum, 1);
        assert_eq!(d.device.devnum, 7);
        assert_eq!(d.device.b_num_interfaces, 2);
        assert_eq!(d.interfaces.len(), 2);
        assert_eq!(d.interfaces[0].class, 3);
        assert_eq!(d.product.as_deref(), Some("Unifying Receiver"));
        assert_eq!(d.usbip_status, Some(1));
        assert_eq!(d.authorized, Some(false));
        assert!(!d.is_exported());
        assert!(!d.is_in_use());
    }

    #[test]
    fn root_hubs_and_interfaces_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let usb1 = root.path().join("bus/usb/devices/usb1");
        fs::create_dir_all(&usb1).unwrap();
        write(&usb1, "idVendor", "1d6b\n");
        let iface = root.path().join("bus/usb/devices/1-2:1.0");
        fs::create_dir_all(&iface).unwrap();
        write(&iface, "idVendor", "046d\n");

        let sysfs = Sysfs::with_root(root.path());
        assert!(sysfs.devices().unwrap().is_empty());
    }

    #[test]
    fn speed_mapping() {
        assert_eq!(sysfs_speed_to_usbip("1.5"), USB_SPEED_LOW);
        assert_eq!(sysfs_speed_to_usbip("12"), USB_SPEED_FULL);
        assert_eq!(sysfs_speed_to_usbip("480"), USB_SPEED_HIGH);
        assert_eq!(sysfs_speed_to_usbip("5000"), USB_SPEED_SUPER);
        assert_eq!(sysfs_speed_to_usbip("10000"), USB_SPEED_SUPER_PLUS);
        assert_eq!(sysfs_speed_to_usbip("??"), USB_SPEED_UNKNOWN);
    }

    #[test]
    fn busid_validation_blocks_traversal() {
        assert!(is_safe_busid("1-2"));
        assert!(is_safe_busid("1-2.3"));
        assert!(!is_safe_busid("../etc"));
        assert!(!is_safe_busid("1/2"));
        assert!(!is_safe_busid("usb1"));
        assert!(!is_safe_busid(""));
    }
}
