//! Symmetric peer daemon: every host can both send and receive USB ports.
//!
//! A peer runs the export side (physical-port manager + USB/IP server) and the
//! receive side (control listener + vhci attachment manager) in one process,
//! with one configuration file, one dashboard and one TUI endpoint. Ports are
//! still selected per physical port and every remote port gets its own vhci
//! attachment, so multiple devices on both sides keep working independently.

use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Serialize)]
struct PeerMeta {
    peer_id: String,
    name: String,
    version: &'static str,
    usbip_listen: String,
    advertise: Option<String>,
    control_listen: String,
}

pub struct PeerDaemon {
    cfg: PeerConfig,
    node: Arc<NodeDaemon>,
    client: Arc<ClientDaemon>,
    shutdown: Arc<AtomicBool>,
}

impl PeerDaemon {
    pub fn new(cfg: PeerConfig) -> Result<Arc<Self>> {
        cfg.validate()?;
        let node = NodeDaemon::new_embedded(cfg.node_config())?;
        let client = ClientDaemon::new_embedded(cfg.client_config())?;
        Ok(Arc::new(Self {
            shutdown: Arc::new(AtomicBool::new(false)),
            cfg,
            node,
            client,
        }))
    }

    pub fn run(self: Arc<Self>) -> Result<()> {
        self.install_signals()?;

        let web_handler: web::Handler = {
            let this = Arc::clone(&self);
            Arc::new(move |req| this.handle_http(req))
        };
        let web_addr = web::serve(
            &self.cfg.web_listen,
            web_handler,
            Arc::clone(&self.shutdown),
        )?;
        tracing::info!(
            url = %format!("http://{web_addr}/"),
            peer_id = %self.cfg.peer_id(),
            "peer dashboard"
        );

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
            thread::sleep(Duration::from_millis(100));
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
                    usbip_listen: self.cfg.usbip_listen.clone(),
                    advertise: self.cfg.advertise.clone(),
                    control_listen: self.cfg.control_listen.clone(),
                },
                "local": self.node.view_value(),
                "remote": self.client.view_value(),
            })),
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
    }
}
