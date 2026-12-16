//! Control channel between a node and a client.
//!
//! This is a newline-delimited JSON protocol carried over TCP, authenticated
//! with the same `USBFLOW/1 AUTH <token>` preamble as USB/IP. It exists so a
//! node can push a device change to the client immediately instead of waiting
//! for a poll. The USB data plane remains USB/IP + kernel.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::daemon_state::now_millis;

pub const MAX_CONTROL_LINE: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub busid: String,
    pub vid: u16,
    pub pid: u16,
    pub vid_pid: String,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub speed: String,
    pub busnum: u32,
    pub devnum: u32,
    pub interfaces: usize,
    pub is_hub: bool,
}

impl DeviceSnapshot {
    /// Changes when the device re-enumerates, including a mode switch that
    /// keeps the same busid but gives the device a new address/descriptor.
    pub fn key(&self) -> String {
        format!(
            "{}:{:04x}:{:04x}:{}:{}:{}",
            self.busid, self.vid, self.pid, self.devnum, self.busnum, self.speed
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortState {
    pub busid: String,
    pub enabled: bool,
    pub present: bool,
    pub exported: bool,
    pub in_use: bool,
    pub is_hub: bool,
    pub device: Option<DeviceSnapshot>,
    pub error: Option<String>,
    pub updated_at: u64,
}

impl PortState {
    pub fn empty(busid: impl Into<String>, enabled: bool) -> Self {
        Self {
            busid: busid.into(),
            enabled,
            present: false,
            exported: false,
            in_use: false,
            is_hub: false,
            device: None,
            error: None,
            updated_at: now_millis(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeInfo {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub usbip_port: u16,
    /// Empty means "derive from the control connection's source address".
    #[serde(default)]
    pub advertise: Option<String>,
    pub ports: Vec<PortState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMsg {
    Hello {
        node_id: String,
        name: String,
        version: String,
        usbip_port: u16,
        #[serde(default)]
        advertise: Option<String>,
        ports: Vec<PortState>,
    },
    State {
        seq: u64,
        ports: Vec<PortState>,
    },
    Ping {
        ts: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Welcome {
        approved: bool,
        #[serde(default)]
        message: Option<String>,
    },
    Ping {
        ts: u64,
    },
    Pong {
        ts: u64,
    },
    SetPort {
        busid: String,
        enabled: bool,
    },
}

/// A TCP stream with a retained partial-line buffer. One thread owns it and
/// alternates between `recv` (with a timeout) and `send`.
pub struct JsonStream {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl JsonStream {
    pub fn new(stream: TcpStream) -> Self {
        stream.set_nodelay(true).ok();
        stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    pub fn send<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        self.stream
            .write_all(&line)
            .and_then(|_| self.stream.flush())
            .context("writing control message")
    }

    /// Returns `None` on a read timeout. A partial JSON line is kept for the
    /// next call.
    pub fn recv<T: DeserializeOwned>(&mut self, timeout: Duration) -> Result<Option<T>> {
        self.stream.set_read_timeout(Some(timeout)).ok();
        loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                let text = std::str::from_utf8(&line[..line.len() - 1])
                    .context("control message is not UTF-8")?
                    .trim();
                if text.is_empty() {
                    continue;
                }
                return serde_json::from_str(text)
                    .map(Some)
                    .with_context(|| format!("invalid control message: {text}"));
            }
            if self.buf.len() > MAX_CONTROL_LINE {
                bail!("control line exceeds {MAX_CONTROL_LINE} bytes");
            }
            let mut tmp = [0u8; 8192];
            match self.stream.read(&mut tmp) {
                Ok(0) => bail!("control connection closed"),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(err) => return Err(err).context("reading control message"),
            }
        }
    }

    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Resolve the USB/IP endpoint a client should use for a node.
///
/// `advertise` may be a bare host/IP or a full `host:port`. A bare host uses
/// the node's advertised USB/IP port.
pub fn data_endpoint(
    advertise: Option<&str>,
    peer_ip: std::net::IpAddr,
    usbip_port: u16,
) -> Result<crate::client::Endpoint> {
    if let Some(advertise) = advertise.map(str::trim).filter(|s| !s.is_empty()) {
        let mut endpoint = crate::client::Endpoint::parse(advertise)?;
        if !has_explicit_port(advertise) {
            endpoint.port = usbip_port;
        }
        return Ok(endpoint);
    }
    let host = if peer_ip.is_ipv6() {
        format!("[{peer_ip}]")
    } else {
        peer_ip.to_string()
    };
    crate::client::Endpoint::parse(&format!("{host}:{usbip_port}"))
}

fn has_explicit_port(input: &str) -> bool {
    if input.starts_with('[') {
        return input
            .rfind(']')
            .map(|idx| input[idx + 1..].starts_with(':'))
            .unwrap_or(false);
    }
    input.matches(':').count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrip() {
        let msg = NodeMsg::Hello {
            node_id: "rumah".into(),
            name: "Laptop".into(),
            version: "0.2.0".into(),
            usbip_port: 3240,
            advertise: None,
            ports: vec![PortState::empty("1-2", true)],
        };
        let raw = serde_json::to_string(&msg).unwrap();
        assert!(raw.contains("\"type\":\"hello\""));
        let back: NodeMsg = serde_json::from_str(&raw).unwrap();
        match back {
            NodeMsg::Hello { node_id, ports, .. } => {
                assert_eq!(node_id, "rumah");
                assert_eq!(ports[0].busid, "1-2");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn data_endpoint_uses_peer_ip_and_port() {
        let ep = data_endpoint(None, "10.8.0.1".parse().unwrap(), 4242).unwrap();
        assert_eq!(ep.display(), "10.8.0.1:4242");
        let ep =
            data_endpoint(Some("192.168.1.5:3240"), "10.8.0.1".parse().unwrap(), 4242).unwrap();
        assert_eq!(ep.display(), "192.168.1.5:3240");
    }
}
