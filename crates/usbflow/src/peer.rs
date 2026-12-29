//! Symmetric peer daemon: every host can both send and receive USB ports.
//!
//! A peer runs the export side (physical-port manager + USB/IP server) and the
//! receive side (control links + vhci attachment manager) in one process,
//! with one configuration file, one shared TCP port, and one dashboard/TUI
//! endpoint. The shared listener multiplexes HTTP, newline-JSON control and
//! USB/IP by inspecting the first byte without consuming it, so the kernel
//! handoff still receives the complete USB/IP stream.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::Serialize;

use crate::client_daemon::ClientDaemon;
use crate::node::NodeDaemon;
use crate::peer_config::PeerConfig;
use crate::web::{self, Request, Response};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_DISPATCH_CONNECTIONS: usize = 128;

/// First byte of the USB/IP v1.1.1 version field (`0x0111`, big-endian).
const USBIP_FIRST_BYTE: u8 = 0x01;

#[derive(Serialize)]
struct PeerMeta {
    peer_id: String,
    name: String,
    version: &'static str,
    listen: String,
    advertise: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Http,
    Control,
    UsbIp,
}

/// Classify an inbound connection from its first byte. HTTP methods are
/// uppercase ASCII pairs/tokens, control frames are JSON objects, and USB/IP
/// PDUs begin with the 2-byte protocol version (high byte `0x01`).
fn classify_first_byte(byte: u8) -> Option<Protocol> {
    match byte {
        USBIP_FIRST_BYTE => Some(Protocol::UsbIp),
        b'{' => Some(Protocol::Control),
        b'A'..=b'Z' => Some(Protocol::Http),
        _ => None,
    }
}

struct ConnectionGuard<'a>(&'a AtomicUsize);

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct PeerDaemon {
    cfg: PeerConfig,
    node: Arc<NodeDaemon>,
    client: Arc<ClientDaemon>,
    shutdown: Arc<AtomicBool>,
    active_connections: AtomicUsize,
}

impl PeerDaemon {
    pub fn new(cfg: PeerConfig) -> Result<Arc<Self>> {
        cfg.validate()?;
        let node = NodeDaemon::new_embedded(cfg.node_config())?;
        let client = ClientDaemon::new_embedded(cfg.client_config())?;
        Ok(Arc::new(Self {
            shutdown: Arc::new(AtomicBool::new(false)),
            active_connections: AtomicUsize::new(0),
            cfg,
            node,
            client,
        }))
    }

    pub fn run(self: Arc<Self>) -> Result<()> {
        self.install_signals()?;

        let addr: SocketAddr = self
            .cfg
            .listen
            .parse()
            .with_context(|| format!("invalid listen address {:?}", self.cfg.listen))?;
        let listener =
            TcpListener::bind(addr).with_context(|| format!("cannot listen on {addr}"))?;
        listener.set_nonblocking(true)?;
        let bound = listener.local_addr().unwrap_or(addr);
        tracing::info!(
            listen = %bound,
            url = %format!("http://{bound}/"),
            peer_id = %self.cfg.peer_id(),
            "usbflow peer ready (HTTP, control and USB/IP share one port)"
        );
        if !bound.ip().is_loopback() {
            tracing::warn!(
                "listener is reachable on a non-loopback address; keep it behind \
                 WireGuard/firewall because Usb/IP and HTTP are unauthenticated"
            );
        }

        let node_flag = self.node.shutdown_handle();
        let client_flag = self.client.shutdown_handle();
        let node = Arc::clone(&self.node);
        let client = Arc::clone(&self.client);
        let node_thread = thread::Builder::new()
            .name("usbflow-peer-send".into())
            .spawn(move || node.run())?;
        let client_thread = thread::Builder::new()
            .name("usbflow-peer-receive".into())
            .spawn(move || client.run())?;

        while !self.shutdown.load(Ordering::Relaxed)
            && !node_thread.is_finished()
            && !client_thread.is_finished()
        {
            match listener.accept() {
                Ok((stream, peer)) => self.dispatch_connection(stream, peer),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    tracing::warn!(error = %err, "peer accept failed");
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
        // One direction stopped (signal or error): stop the other side too so
        // local drivers are restored and owned vhci attachments are detached.
        self.shutdown.store(true, Ordering::Relaxed);
        node_flag.store(true, Ordering::Relaxed);
        client_flag.store(true, Ordering::Relaxed);
        let node_result = node_thread
            .join()
            .map_err(|_| anyhow!("peer send thread panicked"))?;
        let client_result = client_thread
            .join()
            .map_err(|_| anyhow!("peer receive thread panicked"))?;
        match (node_result, client_result) {
            (Err(err), _) => Err(err),
            (_, Err(err)) => Err(err),
            _ => Ok(()),
        }
    }

    fn dispatch_connection(self: &Arc<Self>, stream: TcpStream, peer: SocketAddr) {
        let active = self.active_connections.fetch_add(1, Ordering::Relaxed) + 1;
        if active > MAX_DISPATCH_CONNECTIONS {
            self.active_connections.fetch_sub(1, Ordering::Relaxed);
            tracing::warn!(%peer, "peer connection limit reached");
            return;
        }
        let this = Arc::clone(self);
        match thread::Builder::new()
            .name(format!("usbflow-peer-{peer}"))
            .spawn(move || {
                let _guard = ConnectionGuard(&this.active_connections);
                if let Err(err) = this.route_connection(stream, peer) {
                    tracing::debug!(%peer, error = %err, "peer connection failed");
                }
            }) {
            Ok(_) => {}
            Err(err) => {
                self.active_connections.fetch_sub(1, Ordering::Relaxed);
                tracing::error!(error = %err, "cannot spawn peer connection thread");
            }
        }
    }

    fn route_connection(self: &Arc<Self>, stream: TcpStream, peer: SocketAddr) -> Result<()> {
        stream.set_nodelay(true).ok();
        stream
            .set_read_timeout(Some(Duration::from_secs(self.cfg.handshake_timeout_secs)))
            .ok();
        match peek_protocol(&stream)? {
            Some(Protocol::Control) => {
                self.client.handle_node_connection(stream, peer);
                Ok(())
            }
            Some(Protocol::UsbIp) => {
                self.node.handle_usbip_connection(stream, peer);
                Ok(())
            }
            Some(Protocol::Http) => {
                let handler: web::Handler = {
                    let this = Arc::clone(self);
                    Arc::new(move |req| this.handle_http(req))
                };
                web::handle_connection(stream, handler, &self.cfg.listen)
            }
            None => Ok(()),
        }
    }

    fn install_signals(&self) -> Result<()> {
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register(sig, Arc::clone(&self.shutdown))
                .context("cannot install signal handler")?;
        }
        Ok(())
    }

    fn handle_http(self: &Arc<Self>, req: &Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => Response::html(include_str!("../web/peer.html")),
            ("GET", "/api/state") => Response::json(&serde_json::json!({
                "peer": PeerMeta {
                    peer_id: self.cfg.peer_id(),
                    name: self.cfg.name(),
                    version: VERSION,
                    listen: self.cfg.listen.clone(),
                    advertise: self.cfg.advertise.clone(),
                },
                "local": self.node.view_value(),
                "remote": self.client.view_value(),
            })),
            _ if is_usbguard_api_path(&req.path) => self.route_node(&req.path, req),
            _ => {
                if let Some(rest) = strip_role_prefix(&req.path, "send") {
                    return self.route_node(&rest, req);
                }
                if let Some(rest) = strip_role_prefix(&req.path, "receive") {
                    return self.route_client(&rest, req);
                }
                Response::error(404, "not found")
            }
        }
    }

    fn route_node(self: &Arc<Self>, path: &str, req: &Request) -> Response {
        let routed = Request {
            method: req.method.clone(),
            path: path.to_string(),
            body: req.body.clone(),
        };
        self.node.handle_http(&routed)
    }

    fn route_client(&self, path: &str, req: &Request) -> Response {
        let routed = Request {
            method: req.method.clone(),
            path: path.to_string(),
            body: req.body.clone(),
        };
        self.client.handle_http(&routed)
    }
}

/// Identify the protocol without consuming the first byte, so the selected
/// handler (and eventually the kernel) observes the complete stream.
fn peek_protocol(stream: &TcpStream) -> Result<Option<Protocol>> {
    let mut first = [0u8; 1];
    let read = stream.peek(&mut first).context("peeking connection")?;
    if read == 0 {
        return Ok(None);
    }
    Ok(classify_first_byte(first[0]))
}

fn is_usbguard_api_path(path: &str) -> bool {
    path == "/api/usbguard" || path.starts_with("/api/usbguard/")
}

fn strip_role_prefix(path: &str, role: &str) -> Option<String> {
    let prefix = format!("/{role}");
    let rest = path.strip_prefix(&prefix)?;
    if rest.is_empty() {
        Some("/".into())
    } else if rest.starts_with('/') {
        Some(rest.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_prefixes_route_only_on_path_boundaries() {
        assert_eq!(
            strip_role_prefix("/send/api/state", "send").as_deref(),
            Some("/api/state")
        );
        assert_eq!(
            strip_role_prefix("/receive/api/ports", "receive").as_deref(),
            Some("/api/ports")
        );
        assert_eq!(strip_role_prefix("/sender/api/state", "send"), None);
        assert_eq!(strip_role_prefix("/send", "send").as_deref(), Some("/"));
        assert!(is_usbguard_api_path("/api/usbguard"));
        assert!(is_usbguard_api_path("/api/usbguard/devices"));
        assert!(!is_usbguard_api_path("/api/usbguardx"));
    }

    #[test]
    fn peek_protocol_does_not_consume_control_bytes() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(b"{\"type\":\"ping\"}\n").unwrap();
            thread::sleep(Duration::from_millis(50));
        });
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(peek_protocol(&stream).unwrap(), Some(Protocol::Control));
        let mut received = Vec::new();
        stream.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"{\"type\":\"ping\"}\n");
        client.join().unwrap();
    }

    #[test]
    fn first_byte_classifies_shared_listener_protocols() {
        assert_eq!(classify_first_byte(b'G'), Some(Protocol::Http));
        assert_eq!(classify_first_byte(b'P'), Some(Protocol::Http));
        assert_eq!(classify_first_byte(b'{'), Some(Protocol::Control));
        assert_eq!(classify_first_byte(0x01), Some(Protocol::UsbIp));
        assert_eq!(classify_first_byte(0x02), None);
        assert_eq!(classify_first_byte(b'g'), None);
    }
}
