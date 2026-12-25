//! Node daemon: owns physical USB ports and publishes them to clients.
//!
//! The daemon combines four local pieces:
//! * [`PortManager`] arms selected busids and keeps them exported;
//! * the USB/IP [`Server`] serves the kernel data plane;
//! * a control link per client pushes port state;
//! * an HTTP dashboard for local port/client selection.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::auth;
use crate::client::Endpoint;
use crate::control::{ClientMsg, JsonStream, NodeMsg, PortState};
use crate::daemon_state::now_millis;
use crate::node_config::NodeConfig;
use crate::ports::PortManager;
use crate::server::{DeviceFilter, Server};
use crate::sysfs::Sysfs;
use crate::system;
use crate::uevent;
use crate::web::{self, Request, Response};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct LinkHandle {
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

#[derive(Debug, Clone, Serialize)]
struct LinkState {
    status: String,
    message: Option<String>,
    connected: bool,
}

impl Default for LinkState {
    fn default() -> Self {
        Self {
            status: "offline".into(),
            message: None,
            connected: false,
        }
    }
}

#[derive(Serialize)]
struct NodeMeta {
    node_id: String,
    name: String,
    version: String,
    usbip_listen: String,
    advertise: Option<String>,
}

#[derive(Serialize)]
struct ClientView {
    endpoint: String,
    status: String,
    message: Option<String>,
    connected: bool,
}

#[derive(Serialize)]
struct NodeView {
    node: NodeMeta,
    ports: Vec<PortState>,
    clients: Vec<ClientView>,
}

pub struct NodeDaemon {
    cfg: NodeConfig,
    token: String,
    node_id: String,
    name: String,
    usbip_port: u16,
    ports: Arc<PortManager>,
    shutdown: Arc<AtomicBool>,
    version: AtomicU64,
    links: Mutex<BTreeMap<String, LinkHandle>>,
    link_status: Mutex<BTreeMap<String, LinkState>>,
    serve_web: bool,
}

impl NodeDaemon {
    pub fn new(cfg: NodeConfig) -> Result<Arc<Self>> {
        Self::new_inner(cfg, true)
    }

    /// Build the export side without its own HTTP listener; used by the
    /// symmetric peer daemon, which serves one combined dashboard/API.
    pub(crate) fn new_embedded(cfg: NodeConfig) -> Result<Arc<Self>> {
        Self::new_inner(cfg, false)
    }

    fn new_inner(cfg: NodeConfig, serve_web: bool) -> Result<Arc<Self>> {
        cfg.validate()?;
        if !system::sysfs_available() {
            anyhow::bail!("/sys/bus/usb is missing: the node daemon needs Linux sysfs");
        }
        if !system::is_root() {
            anyhow::bail!("usbflow must run as root to bind USB devices and write sysfs");
        }
        let token = cfg.token()?;
        let usbip_port = cfg
            .usbip_listen
            .parse::<SocketAddr>()
            .context("invalid usbip_listen")?
            .port();
        let ports = Arc::new(PortManager::new(
            Sysfs::new(),
            cfg.state_file.clone(),
            cfg.modprobe,
            cfg.auto_authorize,
        )?);
        ports.apply_config_clients(cfg.clients.clone())?;

        Ok(Arc::new(Self {
            node_id: cfg.node_id(),
            name: cfg.name(),
            token,
            usbip_port,
            ports,
            shutdown: Arc::new(AtomicBool::new(false)),
            version: AtomicU64::new(1),
            links: Mutex::new(BTreeMap::new()),
            link_status: Mutex::new(BTreeMap::new()),
            serve_web,
            cfg,
        }))
    }

    /// Shared flag that asks the daemon to stop; used by the combined
    /// the symmetric peer daemon to shut the send side down when the other side exits.
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    pub fn run(self: Arc<Self>) -> Result<()> {
        self.install_signals()?;

        // Arm persisted ports before the USB/IP listener starts, so a device
        // that is already plugged in is available on the first client attempt.
        self.ports.start();
        self.ports.sync();
        self.version.fetch_add(1, Ordering::Relaxed);

        let usbip_cfg = self.cfg.usbip_config(&self.token);
        let filter_ports = Arc::clone(&self.ports);
        let filter: DeviceFilter = Arc::new(move |busid, _vid_pid| filter_ports.is_enabled(busid));
        let server = Server::new_with_filter(usbip_cfg, Some(filter))?;
        let server_shutdown = Arc::clone(&self.shutdown);
        let server_thread =
            thread::Builder::new()
                .name("usbflow-usbip".into())
                .spawn(move || {
                    if let Err(err) = server.run_with_shutdown(server_shutdown) {
                        tracing::error!(error = %err, "USB/IP server stopped");
                    }
                })?;

        if self.serve_web {
            let web_handler: web::Handler = {
                let this = Arc::clone(&self);
                Arc::new(move |req| this.handle_http(req))
            };
            let web_addr = web::serve(
                &self.cfg.web_listen,
                web_handler,
                Arc::clone(&self.shutdown),
            )?;
            tracing::info!(url = %format!("http://{web_addr}/"), "node dashboard");
        }

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        if let Err(err) = uevent::spawn(event_tx) {
            tracing::warn!(error = %err, "uevent listener unavailable; using polling");
        }

        // Monitor thread: reconcile on uevents, with a 200 ms poll fallback.
        let monitor = {
            let this = Arc::clone(&self);
            let shutdown = Arc::clone(&self.shutdown);
            thread::Builder::new()
                .name("usbflow-node-monitor".into())
                .spawn(move || {
                    let mut last_json = String::new();
                    while !shutdown.load(Ordering::Relaxed) {
                        let _ = event_rx.recv_timeout(Duration::from_millis(200));
                        while event_rx.try_recv().is_ok() {}
                        this.ports.sync();
                        let snapshot = this.ports.client_snapshot();
                        if let Ok(json) = serde_json::to_string(&snapshot) {
                            if json != last_json {
                                last_json = json;
                                this.version.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })?
        };

        // Link supervisor: one control connection per configured client.
        let supervisor = {
            let this = Arc::clone(&self);
            let shutdown = Arc::clone(&self.shutdown);
            thread::Builder::new()
                .name("usbflow-node-links".into())
                .spawn(move || {
                    while !shutdown.load(Ordering::Relaxed) {
                        this.reconcile_links();
                        thread::sleep(Duration::from_secs(1));
                    }
                    this.stop_links();
                })?
        };

        while !self.shutdown.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }

        tracing::info!("stopping node; restoring local drivers");
        self.stop_links();
        self.ports.shutdown();
        let _ = monitor.join();
        let _ = supervisor.join();
        let _ = server_thread.join();
        Ok(())
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    fn install_signals(&self) -> Result<()> {
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register(sig, Arc::clone(&self.shutdown))
                .context("cannot install signal handler")?;
        }
        Ok(())
    }

    fn reconcile_links(self: &Arc<Self>) {
        let desired = self.ports.clients();
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());

        let stale: Vec<String> = links
            .iter()
            .filter(|(endpoint, handle)| !desired.contains(endpoint) || handle.handle.is_finished())
            .map(|(endpoint, _)| endpoint.clone())
            .collect();
        for endpoint in stale {
            if let Some(handle) = links.remove(&endpoint) {
                handle.stop.store(true, Ordering::Relaxed);
                if handle.handle.is_finished() {
                    let _ = handle.handle.join();
                }
            }
        }

        for endpoint in desired {
            if links.contains_key(&endpoint) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let this = Arc::clone(self);
            let thread_endpoint = endpoint.clone();
            let thread_stop = Arc::clone(&stop);
            match thread::Builder::new()
                .name(format!("usbflow-link-{endpoint}"))
                .spawn(move || this.run_link(&thread_endpoint, thread_stop))
            {
                Ok(handle) => {
                    links.insert(endpoint, LinkHandle { stop, handle });
                }
                Err(err) => {
                    tracing::error!(%endpoint, error = %err, "cannot spawn client link");
                }
            }
        }
        drop(links);
    }

    fn stop_links(&self) {
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        let handles: Vec<LinkHandle> = std::mem::take(&mut *links).into_values().collect();
        drop(links);
        for handle in &handles {
            handle.stop.store(true, Ordering::Relaxed);
        }
        for handle in handles {
            let _ = handle.handle.join();
        }
    }

    fn set_link(&self, endpoint: &str, status: &str, message: Option<String>, connected: bool) {
        let mut map = self.link_status.lock().unwrap_or_else(|e| e.into_inner());
        let previous = map.get(endpoint).map(|state| state.status.clone());
        if previous.as_deref() != Some(status) {
            tracing::info!(%endpoint, %status, message = ?message, "client link");
        }
        map.insert(
            endpoint.to_string(),
            LinkState {
                status: status.to_string(),
                message,
                connected,
            },
        );
    }

    fn run_link(self: Arc<Self>, endpoint: &str, stop: Arc<AtomicBool>) {
        let parsed = match Endpoint::parse(endpoint) {
            Ok(endpoint) => endpoint,
            Err(err) => {
                self.set_link(endpoint, "offline", Some(format!("{err:#}")), false);
                return;
            }
        };

        let mut backoff = Duration::from_secs(1);
        while !self.shutdown.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
            self.set_link(endpoint, "connecting", None, false);
            let result = self.run_link_once(&parsed, &stop);
            if stop.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Relaxed) {
                break;
            }
            match result {
                Ok(()) => {
                    backoff = Duration::from_secs(1);
                }
                Err(err) => {
                    self.set_link(endpoint, "offline", Some(format!("{err:#}")), false);
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                }
            }
            let until = Instant::now() + backoff;
            while Instant::now() < until
                && !stop.load(Ordering::Relaxed)
                && !self.shutdown.load(Ordering::Relaxed)
            {
                thread::sleep(Duration::from_millis(100));
            }
        }
        self.set_link(endpoint, "offline", None, false);
    }

    fn run_link_once(&self, endpoint: &Endpoint, stop: &AtomicBool) -> Result<()> {
        let io_timeout = Duration::from_secs(self.cfg.handshake_timeout_secs);
        let resolve_timeout = io_timeout.min(Duration::from_secs(5));
        let addr = endpoint.resolve_one_timeout(resolve_timeout)?;
        let mut stream = TcpStream::connect_timeout(&addr, resolve_timeout)
            .with_context(|| format!("cannot connect to {}", endpoint.display()))?;
        stream.set_nodelay(true).ok();
        let timeout = io_timeout;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        auth::client_authenticate(&mut stream, &self.token)
            .with_context(|| format!("client {} rejected authentication", endpoint.display()))?;
        stream.set_read_timeout(None).ok();
        stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
        let mut js = JsonStream::new(stream);

        let hello = NodeMsg::Hello {
            node_id: self.node_id.clone(),
            name: self.name.clone(),
            version: VERSION.into(),
            usbip_port: self.usbip_port,
            advertise: self.cfg.advertise.clone(),
            ports: self.ports.client_snapshot(),
        };
        js.send(&hello)?;
        self.set_link(
            &endpoint.display(),
            "pending",
            Some("waiting for client approval".into()),
            true,
        );

        let mut last_version = 0u64;
        let mut last_ping = Instant::now();
        let mut last_rx = Instant::now();
        let mut approved = false;
        loop {
            if self.shutdown.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let version = self.version.load(Ordering::Relaxed);
            if version != last_version {
                js.send(&NodeMsg::State {
                    seq: version,
                    ports: self.ports.client_snapshot(),
                })?;
                last_version = version;
            }
            if last_ping.elapsed() >= Duration::from_secs(2) {
                js.send(&NodeMsg::Ping { ts: now_millis() })?;
                last_ping = Instant::now();
            }

            let received = js.recv::<ClientMsg>(Duration::from_millis(100));
            if matches!(&received, Ok(Some(_))) {
                last_rx = Instant::now();
            }
            match received {
                Ok(Some(ClientMsg::Welcome {
                    approved: now_approved,
                    message,
                })) => {
                    approved = now_approved;
                    if approved {
                        self.set_link(&endpoint.display(), "approved", None, true);
                    } else if message
                        .as_deref()
                        .map(|m| m.to_ascii_lowercase().contains("reject"))
                        .unwrap_or(false)
                    {
                        self.set_link(&endpoint.display(), "rejected", message, true);
                    } else {
                        self.set_link(&endpoint.display(), "pending", message, true);
                    }
                }
                Ok(Some(ClientMsg::SetPort { busid, enabled })) => {
                    if !approved {
                        tracing::warn!(
                            %busid,
                            "ignoring port change from an unapproved client"
                        );
                    } else if let Err(err) = self.ports.set_enabled(&busid, enabled) {
                        tracing::warn!(%busid, error = %err, "client requested invalid port change");
                    } else {
                        self.version.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(Some(ClientMsg::Ping { ts })) => {
                    js.send(&ClientMsg::Pong { ts })?;
                }
                Ok(Some(ClientMsg::Pong { .. })) => {}
                Ok(None) => {
                    if last_rx.elapsed() >= Duration::from_secs(10) {
                        anyhow::bail!("client control connection timed out");
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub(crate) fn view_value(&self) -> serde_json::Value {
        serde_json::to_value(self.view()).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn view(&self) -> NodeView {
        let ports = self.ports.ui_snapshot();
        let statuses = self.link_status.lock().unwrap_or_else(|e| e.into_inner());
        let clients = self
            .ports
            .clients()
            .into_iter()
            .map(|endpoint| {
                let state = statuses.get(&endpoint).cloned().unwrap_or_default();
                ClientView {
                    endpoint,
                    status: state.status,
                    message: state.message,
                    connected: state.connected,
                }
            })
            .collect();
        NodeView {
            node: NodeMeta {
                node_id: self.node_id.clone(),
                name: self.name.clone(),
                version: VERSION.into(),
                usbip_listen: self.cfg.usbip_listen.clone(),
                advertise: self.cfg.advertise.clone(),
            },
            ports,
            clients,
        }
    }

    pub(crate) fn handle_http(self: &Arc<Self>, req: &Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => Response::html(include_str!("../web/node.html")),
            ("GET", "/api/state") => Response::json(&self.view()),
            ("POST", "/api/ports") => {
                #[derive(Deserialize)]
                struct Body {
                    busid: String,
                    enabled: bool,
                }
                match req.json::<Body>() {
                    Ok(body) => match self.ports.set_enabled(&body.busid, body.enabled) {
                        Ok(()) => {
                            self.version.fetch_add(1, Ordering::Relaxed);
                            self.ports.sync();
                            Response::json(&serde_json::json!({ "ok": true }))
                        }
                        Err(err) => Response::error(400, format!("{err:#}")),
                    },
                    Err(err) => Response::error(400, format!("{err:#}")),
                }
            }
            ("POST", "/api/clients") => {
                #[derive(Deserialize)]
                struct Body {
                    action: String,
                    endpoint: String,
                }
                match req.json::<Body>() {
                    Ok(body) => {
                        let result = match body.action.as_str() {
                            "add" => self.ports.add_client(&body.endpoint),
                            "remove" => self.ports.remove_client(&body.endpoint),
                            _ => Err(anyhow::anyhow!("unknown action")),
                        };
                        match result {
                            Ok(()) => {
                                self.reconcile_links();
                                Response::json(&serde_json::json!({ "ok": true }))
                            }
                            Err(err) => Response::error(400, format!("{err:#}")),
                        }
                    }
                    Err(err) => Response::error(400, format!("{err:#}")),
                }
            }
            ("POST", "/api/refresh") => {
                self.ports.sync();
                Response::json(&serde_json::json!({ "ok": true }))
            }
            _ => Response::error(404, "not found"),
        }
    }
}
