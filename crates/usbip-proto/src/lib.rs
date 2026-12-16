//! USB/IP wire protocol v1.1.1 (the protocol implemented by the Linux
//! `usbip-host` / `vhci-hcd` drivers).
//!
//! `usbflow` only implements the *control plane* of USB/IP: device listing
//! (`OP_REQ_DEVLIST`) and import (`OP_REQ_IMPORT`). After a successful import,
//! the TCP socket is handed to the Linux kernel, which speaks the URB data
//! plane (`USBIP_CMD_SUBMIT`, ...) natively. That is exactly how the reference
//! `usbipd` works, and it is why the forwarded device behaves like a real
//! local device (any driver/application can use it).
//!
//! All integers on the wire are big-endian.

use std::fmt;
use std::io::{self, Read, Write};

/// Protocol version 1.1.1 as used by the in-kernel USB/IP implementation.
pub const USBIP_VERSION: u16 = 0x0111;

/// Maximum length of `usbip_usb_device::path`, including the NUL terminator.
pub const SYSFS_PATH_MAX: usize = 256;
/// Maximum length of `usbip_usb_device::busid`, including the NUL terminator.
pub const SYSFS_BUS_ID_SIZE: usize = 32;

/// Size of [`UsbDevice`] on the wire (packed C struct).
pub const USB_DEVICE_WIRE_LEN: usize = 312;
/// Size of [`UsbInterface`] on the wire.
pub const USB_INTERFACE_WIRE_LEN: usize = 4;
/// Size of the common operation header on the wire.
pub const OP_COMMON_WIRE_LEN: usize = 8;

pub const OP_REQUEST: u16 = 0x80 << 8;
pub const OP_REPLY: u16 = 0x00 << 8;

pub const OP_DEVLIST: u16 = 0x05;
pub const OP_REQ_DEVLIST: u16 = OP_REQUEST | OP_DEVLIST;
pub const OP_REP_DEVLIST: u16 = OP_REPLY | OP_DEVLIST;

pub const OP_IMPORT: u16 = 0x03;
pub const OP_REQ_IMPORT: u16 = OP_REQUEST | OP_IMPORT;
pub const OP_REP_IMPORT: u16 = OP_REPLY | OP_IMPORT;

pub const OP_DEVINFO: u16 = 0x02;
pub const OP_REQ_DEVINFO: u16 = OP_REQUEST | OP_DEVINFO;
pub const OP_REP_DEVINFO: u16 = OP_REPLY | OP_DEVINFO;

/// Operation status codes (`op_common.status`).
pub const ST_OK: u32 = 0x00;
pub const ST_NA: u32 = 0x01;
pub const ST_DEV_BUSY: u32 = 0x02;
pub const ST_DEV_ERR: u32 = 0x03;
pub const ST_NODEV: u32 = 0x04;
pub const ST_ERROR: u32 = 0x05;

/// `usbip_device_status` values exposed through `usbip_status` sysfs.
pub const SDEV_ST_AVAILABLE: u8 = 0x01;
pub const SDEV_ST_USED: u8 = 0x02;
pub const SDEV_ST_ERROR: u8 = 0x03;

/// `enum usb_device_speed` values used inside USB/IP PDUs.
pub const USB_SPEED_UNKNOWN: u32 = 0;
pub const USB_SPEED_LOW: u32 = 1;
pub const USB_SPEED_FULL: u32 = 2;
pub const USB_SPEED_HIGH: u32 = 3;
pub const USB_SPEED_WIRELESS: u32 = 4;
pub const USB_SPEED_SUPER: u32 = 5;
pub const USB_SPEED_SUPER_PLUS: u32 = 6;

/// Hard limit against a malicious/huge `ndev` field.
pub const MAX_DEVICES: usize = 4096;

/// Common header for every USB/IP operation PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpHeader {
    pub version: u16,
    pub code: u16,
    pub status: u32,
}

impl OpHeader {
    pub fn new(code: u16, status: u32) -> Self {
        Self {
            version: USBIP_VERSION,
            code,
            status,
        }
    }

    pub fn is_request(self) -> bool {
        self.code & OP_REQUEST != 0
    }

    pub fn reply_code(self) -> u16 {
        self.code & !OP_REQUEST
    }

    pub fn encode(self) -> [u8; OP_COMMON_WIRE_LEN] {
        let mut out = [0u8; OP_COMMON_WIRE_LEN];
        out[0..2].copy_from_slice(&self.version.to_be_bytes());
        out[2..4].copy_from_slice(&self.code.to_be_bytes());
        out[4..8].copy_from_slice(&self.status.to_be_bytes());
        out
    }

    pub fn decode(buf: [u8; OP_COMMON_WIRE_LEN]) -> Self {
        Self {
            version: u16::from_be_bytes([buf[0], buf[1]]),
            code: u16::from_be_bytes([buf[2], buf[3]]),
            status: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
        }
    }
}

/// USB device descriptor as exported by USB/IP.
///
/// Strings are limited to `SYSFS_PATH_MAX - 1` / `SYSFS_BUS_ID_SIZE - 1`
/// bytes and are NUL-padded on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub path: String,
    pub busid: String,
    pub busnum: u32,
    pub devnum: u32,
    pub speed: u32,
    pub id_vendor: u16,
    pub id_product: u16,
    pub bcd_device: u16,
    pub b_device_class: u8,
    pub b_device_subclass: u8,
    pub b_device_protocol: u8,
    pub b_configuration_value: u8,
    pub b_num_configurations: u8,
    pub b_num_interfaces: u8,
}

impl UsbDevice {
    pub fn vid_pid(&self) -> String {
        format!("{:04x}:{:04x}", self.id_vendor, self.id_product)
    }

    pub fn speed_name(&self) -> &'static str {
        speed_name(self.speed)
    }

    /// USB/IP's `devid`, derived from bus/dev numbers. This is what the vhci
    /// sysfs `attach` attribute expects on Linux 6.1.
    pub fn devid(&self) -> u32 {
        (self.busnum << 16) | self.devnum
    }

    pub fn encode(&self) -> [u8; USB_DEVICE_WIRE_LEN] {
        let mut out = [0u8; USB_DEVICE_WIRE_LEN];
        put_cstr(&mut out[0..SYSFS_PATH_MAX], &self.path);
        put_cstr(
            &mut out[SYSFS_PATH_MAX..SYSFS_PATH_MAX + SYSFS_BUS_ID_SIZE],
            &self.busid,
        );
        let mut off = SYSFS_PATH_MAX + SYSFS_BUS_ID_SIZE;
        put_u32(&mut out, off, self.busnum);
        off += 4;
        put_u32(&mut out, off, self.devnum);
        off += 4;
        put_u32(&mut out, off, self.speed);
        off += 4;
        put_u16(&mut out, off, self.id_vendor);
        off += 2;
        put_u16(&mut out, off, self.id_product);
        off += 2;
        put_u16(&mut out, off, self.bcd_device);
        off += 2;
        out[off] = self.b_device_class;
        out[off + 1] = self.b_device_subclass;
        out[off + 2] = self.b_device_protocol;
        out[off + 3] = self.b_configuration_value;
        out[off + 4] = self.b_num_configurations;
        out[off + 5] = self.b_num_interfaces;
        out
    }

    pub fn decode(buf: &[u8; USB_DEVICE_WIRE_LEN]) -> io::Result<Self> {
        let mut off = SYSFS_PATH_MAX + SYSFS_BUS_ID_SIZE;
        let busnum = get_u32(buf, off);
        off += 4;
        let devnum = get_u32(buf, off);
        off += 4;
        let speed = get_u32(buf, off);
        off += 4;
        let id_vendor = get_u16(buf, off);
        off += 2;
        let id_product = get_u16(buf, off);
        off += 2;
        let bcd_device = get_u16(buf, off);
        off += 2;

        Ok(Self {
            path: get_cstr(&buf[0..SYSFS_PATH_MAX]),
            busid: get_cstr(&buf[SYSFS_PATH_MAX..SYSFS_PATH_MAX + SYSFS_BUS_ID_SIZE]),
            busnum,
            devnum,
            speed,
            id_vendor,
            id_product,
            bcd_device,
            b_device_class: buf[off],
            b_device_subclass: buf[off + 1],
            b_device_protocol: buf[off + 2],
            b_configuration_value: buf[off + 3],
            b_num_configurations: buf[off + 4],
            b_num_interfaces: buf[off + 5],
        })
    }
}

/// One interface of an exported device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbInterface {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

impl UsbInterface {
    pub fn encode(self) -> [u8; USB_INTERFACE_WIRE_LEN] {
        [self.class, self.subclass, self.protocol, 0]
    }

    pub fn decode(buf: [u8; USB_INTERFACE_WIRE_LEN]) -> Self {
        Self {
            class: buf[0],
            subclass: buf[1],
            protocol: buf[2],
        }
    }
}

/// A device plus its interfaces, as sent in a devlist reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportableDevice {
    pub device: UsbDevice,
    pub interfaces: Vec<UsbInterface>,
}

pub fn send_op<W: Write>(w: &mut W, code: u16, status: u32) -> io::Result<()> {
    w.write_all(&OpHeader::new(code, status).encode())
}

pub fn recv_op<R: Read>(r: &mut R) -> io::Result<OpHeader> {
    let mut buf = [0u8; OP_COMMON_WIRE_LEN];
    r.read_exact(&mut buf)?;
    Ok(OpHeader::decode(buf))
}

pub fn send_busid<W: Write>(w: &mut W, busid: &str) -> io::Result<()> {
    let mut buf = [0u8; SYSFS_BUS_ID_SIZE];
    put_cstr(&mut buf, busid);
    w.write_all(&buf)
}

pub fn recv_busid<R: Read>(r: &mut R) -> io::Result<String> {
    let mut buf = [0u8; SYSFS_BUS_ID_SIZE];
    r.read_exact(&mut buf)?;
    Ok(get_cstr(&buf))
}

/// Send a full `OP_REP_DEVLIST` PDU.
pub fn send_devlist<W: Write>(w: &mut W, devices: &[ExportableDevice]) -> io::Result<()> {
    send_op(w, OP_REP_DEVLIST, ST_OK)?;
    w.write_all(&(devices.len() as u32).to_be_bytes())?;
    for dev in devices {
        w.write_all(&dev.device.encode())?;
        // The number of interfaces is implicit in `b_num_interfaces`; keep
        // them consistent even if the caller built the vector by hand.
        let declared = usize::from(dev.device.b_num_interfaces);
        for i in 0..declared {
            let intf = dev.interfaces.get(i).copied().unwrap_or_default();
            w.write_all(&intf.encode())?;
        }
    }
    Ok(())
}

/// Receive the body of an `OP_REP_DEVLIST` PDU (header already consumed).
pub fn recv_devlist<R: Read>(r: &mut R) -> io::Result<Vec<ExportableDevice>> {
    let mut raw = [0u8; 4];
    r.read_exact(&mut raw)?;
    let ndev = u32::from_be_bytes(raw) as usize;
    if ndev > MAX_DEVICES {
        return Err(invalid(format!(
            "devlist declares too many devices: {ndev}"
        )));
    }

    let mut out = Vec::with_capacity(ndev);
    for _ in 0..ndev {
        let mut dbuf = [0u8; USB_DEVICE_WIRE_LEN];
        r.read_exact(&mut dbuf)?;
        let device = UsbDevice::decode(&dbuf)?;
        let mut interfaces = Vec::with_capacity(usize::from(device.b_num_interfaces));
        for _ in 0..device.b_num_interfaces {
            let mut ibuf = [0u8; USB_INTERFACE_WIRE_LEN];
            r.read_exact(&mut ibuf)?;
            interfaces.push(UsbInterface::decode(ibuf));
        }
        out.push(ExportableDevice { device, interfaces });
    }
    Ok(out)
}

/// Send a full `OP_REP_IMPORT` PDU (success case).
pub fn send_import_reply<W: Write>(w: &mut W, device: &UsbDevice) -> io::Result<()> {
    send_op(w, OP_REP_IMPORT, ST_OK)?;
    w.write_all(&device.encode())
}

/// Send only the common header of an import reply, e.g. `ST_NODEV`.
pub fn send_import_error<W: Write>(w: &mut W, status: u32) -> io::Result<()> {
    send_op(w, OP_REP_IMPORT, status)
}

/// Receive the device descriptor of a successful `OP_REP_IMPORT` PDU.
///
/// The caller must have already read the common header and checked
/// [`OpHeader::status`] (see [`check_status`]).
pub fn recv_import_reply<R: Read>(r: &mut R) -> io::Result<UsbDevice> {
    let mut buf = [0u8; USB_DEVICE_WIRE_LEN];
    r.read_exact(&mut buf)?;
    UsbDevice::decode(&buf)
}

/// Turn a non-zero status code into an `io::Error`.
pub fn check_status(header: OpHeader) -> io::Result<()> {
    if header.status == ST_OK {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "USB/IP request failed: {} (status {})",
            status_name(header.status),
            header.status
        )))
    }
}

pub fn status_name(status: u32) -> &'static str {
    match status {
        ST_OK => "ok",
        ST_NA => "device not available",
        ST_DEV_BUSY => "device busy",
        ST_DEV_ERR => "device error",
        ST_NODEV => "device not found",
        ST_ERROR => "server error",
        _ => "unknown status",
    }
}

pub fn speed_name(speed: u32) -> &'static str {
    match speed {
        USB_SPEED_LOW => "low-speed",
        USB_SPEED_FULL => "full-speed",
        USB_SPEED_HIGH => "high-speed",
        USB_SPEED_WIRELESS => "wireless",
        USB_SPEED_SUPER => "super-speed",
        USB_SPEED_SUPER_PLUS => "super-speed+",
        _ => "unknown",
    }
}

fn put_cstr(dst: &mut [u8], value: &str) {
    let max = dst.len().saturating_sub(1);
    let bytes = value.as_bytes();
    let n = bytes.len().min(max);
    dst[..n].copy_from_slice(&bytes[..n]);
    if n < dst.len() {
        dst[n] = 0;
    }
}

fn get_cstr(src: &[u8]) -> String {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    String::from_utf8_lossy(&src[..end]).into_owned()
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_be_bytes());
}

fn put_u16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_be_bytes());
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn get_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

impl fmt::Display for UsbDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {}",
            self.busid,
            self.vid_pid(),
            speed_name(self.speed)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_device() -> UsbDevice {
        UsbDevice {
            path: "/sys/devices/pci0000:00/0000:00:14.0/usb1/1-2".into(),
            busid: "1-2".into(),
            busnum: 1,
            devnum: 7,
            speed: USB_SPEED_HIGH,
            id_vendor: 0x046d,
            id_product: 0xc52b,
            bcd_device: 0x1201,
            b_device_class: 0,
            b_device_subclass: 0,
            b_device_protocol: 0,
            b_configuration_value: 1,
            b_num_configurations: 1,
            b_num_interfaces: 2,
        }
    }

    #[test]
    fn device_wire_size_matches_c_struct() {
        // path(256) + busid(32) + busnum/devnum/speed(12) +
        // idVendor/idProduct/bcdDevice(6) + 6 bytes of u8 fields.
        assert_eq!(USB_DEVICE_WIRE_LEN, 312);
        assert_eq!(sample_device().encode().len(), 312);
        assert_eq!(OP_COMMON_WIRE_LEN, 8);
    }

    #[test]
    fn op_header_is_big_endian() {
        let h = OpHeader::new(OP_REQ_DEVLIST, 0);
        assert_eq!(h.encode(), [0x01, 0x11, 0x80, 0x05, 0, 0, 0, 0]);
        assert_eq!(OpHeader::decode(h.encode()), h);
        assert!(h.is_request());
        assert_eq!(h.reply_code(), OP_REP_DEVLIST);
    }

    #[test]
    fn device_roundtrip() {
        let dev = sample_device();
        let decoded = UsbDevice::decode(&dev.encode()).unwrap();
        assert_eq!(decoded, dev);
        assert_eq!(decoded.devid(), (1 << 16) | 7);
    }

    #[test]
    fn strings_are_truncated_and_nul_terminated() {
        let mut dev = sample_device();
        dev.path = "x".repeat(400);
        dev.busid = "y".repeat(64);
        let encoded = dev.encode();
        assert_eq!(encoded[SYSFS_PATH_MAX - 1], 0);
        assert_eq!(encoded[SYSFS_PATH_MAX + SYSFS_BUS_ID_SIZE - 1], 0);
        let decoded = UsbDevice::decode(&encoded).unwrap();
        assert_eq!(decoded.path.len(), SYSFS_PATH_MAX - 1);
        assert_eq!(decoded.busid.len(), SYSFS_BUS_ID_SIZE - 1);
    }

    #[test]
    fn devlist_roundtrip() {
        let dev = sample_device();
        let devices = vec![ExportableDevice {
            device: dev,
            interfaces: vec![
                UsbInterface {
                    class: 3,
                    subclass: 1,
                    protocol: 1,
                },
                UsbInterface {
                    class: 3,
                    subclass: 0,
                    protocol: 0,
                },
            ],
        }];

        let mut wire = Vec::new();
        send_devlist(&mut wire, &devices).unwrap();
        let mut cursor = Cursor::new(&wire);
        let header = recv_op(&mut cursor).unwrap();
        assert_eq!(header.code, OP_REP_DEVLIST);
        check_status(header).unwrap();
        assert_eq!(recv_devlist(&mut cursor).unwrap(), devices);
    }

    #[test]
    fn import_roundtrip() {
        let dev = sample_device();
        let mut wire = Vec::new();
        send_import_reply(&mut wire, &dev).unwrap();
        let mut cursor = Cursor::new(&wire);
        let header = recv_op(&mut cursor).unwrap();
        assert_eq!(header.code, OP_REP_IMPORT);
        check_status(header).unwrap();
        assert_eq!(recv_import_reply(&mut cursor).unwrap(), dev);
    }

    #[test]
    fn truncated_pdu_is_an_error() {
        let mut wire = vec![0u8; 20];
        let mut cursor = Cursor::new(&mut wire);
        let header = recv_op(&mut cursor).unwrap();
        assert_eq!(header.version, 0);
        assert!(recv_import_reply(&mut cursor).is_err());
    }

    #[test]
    fn huge_devlist_count_is_rejected() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&u32::MAX.to_be_bytes());
        let err = recv_devlist(&mut Cursor::new(wire)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
