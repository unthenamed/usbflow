//! USB/IP client: remote list/import plus local vhci attach.

use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use usbip_proto::{
    self, check_status, ExportableDevice, UsbDevice, OP_REP_DEVLIST, OP_REP_IMPORT, OP_REQ_DEVLIST,
    OP_REQ_IMPORT, ST_DEV_BUSY, ST_DEV_ERR, ST_NODEV, ST_OK, USBIP_VERSION,
};

use crate::auth;
use crate::vhci::{Vhci, VhciPort};
use usbip_proto::USB_SPEED_SUPER;
use usbip_proto::USB_SPEED_SUPER_PLUS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            bail!("empty host");
        }
        if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("invalid endpoint {input:?}");
        }
        // [::1]:3240
        if let Some(rest) = input.strip_prefix('[') {
            let (host, tail) = rest
                .split_once(']')
                .with_context(|| format!("invalid IPv6 endpoint {input:?}"))?;
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                bail!("invalid IPv6 endpoint {input:?}");
            }
            let port = match tail.strip_prefix(':') {
                Some(p) => parse_endpoint_port(p, input)?,
                None if tail.is_empty() => crate::config::DEFAULT_PORT,
                _ => bail!("invalid endpoint {input:?}"),
            };
            return Ok(Self {
                host: host.to_string(),
                port,
            });
        }
        let colon_count = input.matches(':').count();
        if colon_count == 1 {
            let (host, port) = input.rsplit_once(':').unwrap();
            if host.is_empty() {
                bail!("invalid endpoint {input:?}");
            }
            return Ok(Self {
                host: host.to_string(),
                port: parse_endpoint_port(port, input)?,
            });
        }
        if colon_count > 1 {
            // Only a complete bracketed IPv6 address may carry a port.
            if input.parse::<std::net::Ipv6Addr>().is_err() {
                bail!("IPv6 addresses must be wrapped in brackets when a port is given: {input:?}");
            }
            return Ok(Self {
                host: input.to_string(),
                port: crate::config::DEFAULT_PORT,
            });
        }
        // Bare hostname or IPv4.
        Ok(Self {
            host: input.to_string(),
            port: crate::config::DEFAULT_PORT,
        })
    }

    pub fn display(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Resolve the endpoint to its first address, bounded by `timeout`.
    pub fn resolve_one_timeout(&self, timeout: Duration) -> Result<SocketAddr> {
        resolve_addrs(&self.host, self.port, timeout)?
            .into_iter()
            .next()
            .with_context(|| format!("{} resolved to no address", self.display()))
    }

    fn connect(&self, timeout: Duration) -> Result<TcpStream> {
        let addrs = resolve_addrs(&self.host, self.port, timeout)
            .with_context(|| format!("cannot resolve {}", self.display()))?;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => {
                    stream.set_nodelay(true).ok();
                    stream.set_read_timeout(Some(timeout)).ok();
                    stream.set_write_timeout(Some(timeout)).ok();
                    return Ok(stream);
                }
                Err(err) => last_err = Some(err),
            }
        }
        match last_err {
            Some(err) => Err(err).with_context(|| format!("cannot connect to {}", self.display())),
            None => bail!("cannot resolve {}", self.display()),
        }
    }
}

fn resolve_addrs(host: &str, port: u16, timeout: Duration) -> Result<Vec<SocketAddr>> {
    let (tx, rx) = mpsc::channel();
    let lookup_host = host.to_string();
    thread::Builder::new()
        .name("usbflow-resolve".into())
        .spawn(move || {
            let result = (lookup_host.as_str(), port)
                .to_socket_addrs()
                .map(|addrs| addrs.collect::<Vec<_>>());
            let _ = tx.send(result);
        })
        .context("cannot spawn resolver thread")?;
    let addrs = match rx.recv_timeout(timeout) {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(err)) => return Err(err).with_context(|| format!("cannot resolve {host}:{port}")),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            bail!("resolving {host}:{port} timed out")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("resolver thread failed for {host}:{port}")
        }
    };
    if addrs.is_empty() {
        bail!("{host}:{port} resolved to no address");
    }
    Ok(addrs)
}

fn parse_endpoint_port(raw: &str, input: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid port in {input:?}");
    }
    let port: u16 = raw
        .parse()
        .with_context(|| format!("invalid port in {input:?}"))?;
    if port == 0 {
        bail!("port must be greater than zero in {input:?}");
    }
    Ok(port)
}

#[derive(Debug)]
pub struct ImportedDevice {
    pub device: UsbDevice,
    pub stream: TcpStream,
}

pub fn connect(endpoint: &Endpoint, token: Option<&str>, timeout: Duration) -> Result<TcpStream> {
    let mut stream = endpoint.connect(timeout)?;
    if let Some(token) = token {
        auth::client_authenticate(&mut stream, token)?;
    }
    Ok(stream)
}

pub fn list(
    endpoint: &Endpoint,
    token: Option<&str>,
    timeout: Duration,
) -> Result<Vec<ExportableDevice>> {
    let mut stream = connect(endpoint, token, timeout)?;
    usbip_proto::send_op(&mut stream, OP_REQ_DEVLIST, 0)?;
    stream.flush().ok();

    let header = usbip_proto::recv_op(&mut stream).context("reading devlist reply")?;
    if header.version != USBIP_VERSION {
        bail!(
            "unexpected USB/IP protocol version {:#06x} from {}",
            header.version,
            endpoint.display()
        );
    }
    if header.code != OP_REP_DEVLIST {
        bail!("unexpected reply code {:#06x}", header.code);
    }
    check_status(header).with_context(|| {
        format!(
            "server {} refused the device list{}",
            endpoint.display(),
            if token.is_none() {
                " (does it require a token?)"
            } else {
                ""
            }
        )
    })?;
    usbip_proto::recv_devlist(&mut stream).context("reading device list")
}

pub fn import(
    endpoint: &Endpoint,
    busid: &str,
    token: Option<&str>,
    timeout: Duration,
) -> Result<ImportedDevice> {
    let mut stream = connect(endpoint, token, timeout)?;
    usbip_proto::send_op(&mut stream, OP_REQ_IMPORT, 0)?;
    usbip_proto::send_busid(&mut stream, busid)?;
    stream.flush().ok();

    let header = usbip_proto::recv_op(&mut stream).context("reading import reply")?;
    if header.version != USBIP_VERSION {
        bail!(
            "unexpected USB/IP protocol version {:#06x} from {}",
            header.version,
            endpoint.display()
        );
    }
    if header.code != OP_REP_IMPORT {
        bail!("unexpected reply code {:#06x}", header.code);
    }
    if header.status != ST_OK {
        let hint = match header.status {
            ST_NODEV => "device is not exported on the server",
            ST_DEV_BUSY => "device is already in use by another client",
            ST_DEV_ERR => "server could not access the device",
            _ => "server refused the import",
        };
        bail!(
            "cannot import {busid}: {} (status {}) — {hint}",
            usbip_proto::status_name(header.status),
            header.status
        );
    }

    let device = usbip_proto::recv_import_reply(&mut stream).context("reading device info")?;
    if device.busid != busid {
        bail!(
            "server returned busid {:?}, expected {:?}",
            device.busid,
            busid
        );
    }
    Ok(ImportedDevice { device, stream })
}

#[derive(Debug)]
pub struct AttachResult {
    pub device: UsbDevice,
    pub port: VhciPort,
}

/// Import a remote device and attach it to the local vhci-hcd.
///
/// On success the TCP socket is owned by the kernel; the userspace stream is
/// closed by this function (the kernel keeps its own reference).
pub fn attach(
    endpoint: &Endpoint,
    busid: &str,
    token: Option<&str>,
    timeout: Duration,
    requested_port: Option<u32>,
    sys_root: &Path,
    allow_modprobe: bool,
) -> Result<AttachResult> {
    let imported = prepare_import(endpoint, busid, token, timeout, sys_root, allow_modprobe)?;
    attach_imported(imported, requested_port, sys_root, allow_modprobe)
}

/// Check local capacity and run the USB/IP import handshake.
///
/// Kept separate from [`attach_imported`] so a daemon can run the slow network
/// handshake for several ports in parallel and only serialize the fast local
/// vhci step.
pub fn prepare_import(
    endpoint: &Endpoint,
    busid: &str,
    token: Option<&str>,
    timeout: Duration,
    sys_root: &Path,
    allow_modprobe: bool,
) -> Result<ImportedDevice> {
    // Check local capacity before importing. A successful import marks the
    // remote device busy in the kernel, so failing afterwards (no vhci port)
    // would make the next attach hit ST_DEV_BUSY until the server's session
    // monitor notices the closed socket.
    let vhci = Vhci::ensure(sys_root, allow_modprobe)?;
    if !vhci.ports()?.iter().any(|port| port.is_free()) {
        bail!("no free vhci port for an incoming device");
    }
    import(endpoint, busid, token, timeout)
}

/// Write an imported device into a free vhci port.
pub fn attach_imported(
    imported: ImportedDevice,
    requested_port: Option<u32>,
    sys_root: &Path,
    allow_modprobe: bool,
) -> Result<AttachResult> {
    use std::os::fd::AsRawFd;

    let vhci = Vhci::ensure(sys_root, allow_modprobe)?;
    let want_super = matches!(
        imported.device.speed,
        USB_SPEED_SUPER | USB_SPEED_SUPER_PLUS
    );
    // Prefer the port this attachment used before so a mode switch keeps the
    // same local topology. Fall back to any free port when it is gone, on the
    // wrong speed hub, or already reused by another attachment.
    let reuse = requested_port.and_then(|port| {
        vhci.ports()
            .ok()?
            .into_iter()
            .find(|p| p.port == port && p.is_free() && (p.hub == "ss") == want_super)
    });
    let port = match reuse {
        Some(port) => port,
        None => vhci.free_port(imported.device.speed)?.with_context(|| {
            format!(
                "no free vhci port for {} (detach an existing device first)",
                imported.device.speed_name()
            )
        })?,
    };

    let fd = imported.stream.as_raw_fd();
    // The kernel now owns the socket. Do not leak the handshake timeouts into
    // the USB/IP data plane; SO_RCVTIMEO on an idle URB stream causes
    // intermittent disconnects.
    imported.stream.set_read_timeout(None).ok();
    imported.stream.set_write_timeout(None).ok();
    vhci.attach(port.port, fd, &imported.device)?;

    // Dropping the stream closes our fd; the kernel grabbed a reference to
    // the socket during the sysfs write, so the USB/IP session stays alive.
    drop(imported.stream);

    let mut port = port;
    // Give the kernel a moment to mark the port as used and enumerate.
    for _ in 0..40 {
        if let Ok(ports) = vhci.ports() {
            if let Some(now) = ports.into_iter().find(|p| p.port == port.port) {
                port = now;
                if port.is_used() {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !port.is_used() {
        // Do not report an attachment the kernel never activated: the daemon
        // would keep a dead slot and never retry the import.
        let _ = vhci.detach(port.port);
        bail!(
            "vhci port {} did not become active after attaching {}",
            port.port,
            imported.device.busid
        );
    }

    Ok(AttachResult {
        device: imported.device,
        port,
    })
}

/// Detach a vhci port.
pub fn detach(port: u32, sys_root: &Path, allow_modprobe: bool) -> Result<()> {
    let vhci = Vhci::ensure(sys_root, allow_modprobe)?;
    vhci.detach(port)
}

/// Build a helpful hint for `Connection refused` errors.
pub fn explain_io(err: &io::Error) -> Option<&'static str> {
    match err.kind() {
        io::ErrorKind::ConnectionRefused => Some(
            "is `usbflow` running on the peer, and is the port reachable (WireGuard/firewall)?",
        ),
        io::ErrorKind::TimedOut => Some("handshake timed out (network or token problem?)"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_timeout_returns_local_address() {
        let endpoint = Endpoint::parse("127.0.0.1:3240").unwrap();
        let addr = endpoint
            .resolve_one_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(addr.port(), 3240);
        assert!(addr.ip().is_loopback());
    }

    #[test]
    fn endpoint_parsing() {
        assert_eq!(
            Endpoint::parse("vps.example.com").unwrap(),
            Endpoint {
                host: "vps.example.com".into(),
                port: 3240
            }
        );
        assert_eq!(
            Endpoint::parse("10.0.0.2:4000").unwrap(),
            Endpoint {
                host: "10.0.0.2".into(),
                port: 4000
            }
        );
        assert_eq!(
            Endpoint::parse("[fd00::1]:3240").unwrap(),
            Endpoint {
                host: "fd00::1".into(),
                port: 3240
            }
        );
        assert_eq!(Endpoint::parse("[fd00::1]").unwrap().port, 3240);
        assert!(Endpoint::parse("host:notaport").is_err());
        assert!(Endpoint::parse("host:0").is_err());
        assert!(Endpoint::parse("[::1]:0").is_err());
        assert!(Endpoint::parse("[not:ipv6]:3240").is_err());
        assert!(Endpoint::parse("fd00::1").is_ok());
        assert!(Endpoint::parse("fd00::1:zz").is_err());
        assert!(Endpoint::parse("").is_err());
        assert_eq!(
            Endpoint::parse("[fd00::1]:3240").unwrap().display(),
            "[fd00::1]:3240"
        );
    }
}
