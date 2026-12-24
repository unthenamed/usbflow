//! Client daemon: accepts nodes, tracks their ports and attaches the selected
//! ones to the local `vhci-hcd`.
//!
//! The client is passive on the control channel: nodes dial in, so a node
//! behind NAT still works. For every approved node port the client runs the
//! USB/IP import handshake and writes the socket into a vhci port. When the
//! node reports a new device identity (replug or mode switch) the old vhci
//! device is detached and the new one attached immediately.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::auth::{self, FirstPacket};
use crate::client;
use crate::client_config::ClientConfig;
use crate::control::{self, ClientMsg, JsonStream, NodeMsg, PortState};
use crate::daemon_state::{load_or_default, save, AttachmentRecord, ClientState};
use crate::system;
use crate::web::{self, Request, Response};

const ATTACH_TICK: Duration = Duration::from_millis(100);
const MAX_NODE_CONNECTIONS: usize = 64;
/// Keep an emptied port's vhci device briefly; a mode switch can re-use the
/// same busid within a few hundred milliseconds.
const ABSENT_GRACE: Duration = Duration::from_millis(300);

/// A port is attachable only after the node has actually bound it to
/// `usbip-host`. Importing a device that is still owned by a local driver just
/// burns a retry slot and, on a short-lived bootloader mode, can miss the mode
/// entirely.
fn port_ready(port: &PortState, own_attached: bool) -> bool {
    port.present
        && !port.is_hub
        && port.exported
        && (!port.in_use || own_attached)
        && port.device.is_some()
}

fn apply_config_auto_approve(state: &mut ClientState, configured: bool) -> bool {
    if state.config_auto_approve == Some(configured) {
        return false;
    }
    state.auto_approve = None;
    state.config_auto_approve = Some(configured);
    true
}

struct NodeLink {
    writer: Mutex<TcpStream>,
}

impl NodeLink {
    fn send(&self, msg: &ClientMsg) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::Write;
        writer.write_all(&line).context("writing to node")?;
        writer.flush().ok();
        Ok(())
    }

    fn shutdown(&self) {
        if let Ok(writer) = self.writer.lock() {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
    }
}

struct NodeRecord {
    node_id: String,
    name: String,
    version: String,
    usbip_port: u16,
    advertise: Option<String>,
    peer: SocketAddr,
    connected: bool,
    last_seen: Instant,
    disconnected_at: Option<Instant>,
    ports: Vec<PortState>,
    link: Option<Arc<NodeLink>>,
    generation: u64,
}

#[derive(Clone)]
struct Slot {
    vhci_port: u32,
    busid: String,
    /// Remote `devid` and kernel socket fd reported by vhci. Together with the
    /// local busid they identify *this* attachment, so a slot never detaches a
    /// vhci port that was reused by another node.
    devid: u32,
    sockfd: u32,
    device_key: String,
    vid_pid: String,
    status: String,
    error: Option<String>,
    next_attempt: Option<Instant>,
    absent_since: Option<Instant>,
}

impl Slot {
    /// Failed attaches and other error slots use an empty busid; a real
    /// attachment always carries the local vhci busid, even when it owns port 0.
    fn owns_port(&self) -> bool {
        !self.busid.is_empty()
    }
}

#[derive(Serialize)]
struct ClientView {
    auto_approve: bool,
    nodes: Vec<NodeView>,
}

#[derive(Serialize)]
struct NodeView {
    node_id: String,
    name: String,
    version: String,
    peer: String,
    connected: bool,
    status: String,
    enabled: bool,
    last_seen_secs: u64,
    ports: Vec<PortView>,
}

#[derive(Serialize)]
struct PortView {
    #[serde(flatten)]
    port: PortState,
    client_enabled: bool,
    attachment: Option<AttachmentView>,
}

#[derive(Serialize)]
struct AttachmentView {
    vhci_port: u32,
    status: String,
    error: Option<String>,
    device_key: String,
    vid_pid: String,
}

pub struct ClientDaemon {
    cfg: ClientConfig,
    token: String,
    state: Mutex<ClientState>,
    nodes: Mutex<BTreeMap<String, NodeRecord>>,
    slots: Mutex<BTreeMap<String, Slot>>,
    attach_inflight: Mutex<BTreeSet<String>>,
    attach_workers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Serializes only the local vhci attach step. The network handshakes run
    /// in parallel, but two workers must not race for the same free vhci port.
    attach_lock: Mutex<()>,
    shutdown: Arc<AtomicBool>,
    version: AtomicU64,
    sys_root: PathBuf,
    serve_web: bool,
}

impl ClientDaemon {
    pub fn new(cfg: ClientConfig) -> Result<Arc<Self>> {
        Self::new_inner(cfg, true)
    }

    /// Build the receive side without its own HTTP listener; used by the
    /// symmetric peer daemon, which serves one combined dashboard/API.
    pub(crate) fn new_embedded(cfg: ClientConfig) -> Result<Arc<Self>> {
        Self::new_inner(cfg, false)
    }

    fn new_inner(cfg: ClientConfig, serve_web: bool) -> Result<Arc<Self>> {
        cfg.validate()?;
        if !system::sysfs_available() {
            anyhow::bail!("/sys/bus/usb is missing: the client daemon needs Linux sysfs");
        }
        if !system::is_root() {
            anyhow::bail!("usbflow must run as root to attach devices to vhci-hcd");
        }
        let token = cfg.token()?;
        let mut state: ClientState = load_or_default(&cfg.state_file)?;
        // Config is authoritative when it changes: clear the dashboard
        // override so the edited `peer.toml` value takes effect on restart.
        if apply_config_auto_approve(&mut state, cfg.auto_approve) {
            if let Err(err) = save(&cfg.state_file, &state) {
                tracing::warn!(error = %err, "cannot persist applied config default");
            }
        }
        Ok(Arc::new(Self {
            token,
            state: Mutex::new(state),
            nodes: Mutex::new(BTreeMap::new()),
            slots: Mutex::new(BTreeMap::new()),
            attach_inflight: Mutex::new(BTreeSet::new()),
            attach_workers: Mutex::new(Vec::new()),
            attach_lock: Mutex::new(()),
            shutdown: Arc::new(AtomicBool::new(false)),
            version: AtomicU64::new(1),
            sys_root: PathBuf::from("/sys"),
            serve_web,
            cfg,
        }))
    }

    /// Shared flag that asks the daemon to stop; used by the combined
    /// the symmetric peer daemon to shut the receive side down when the other side exits.
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    pub fn run(self: Arc<Self>) -> Result<()> {
        self.install_signals()?;
        // A previous daemon may have left vhci devices attached. They are not
        // recoverable from userspace state, and they keep the few vhci ports
        // occupied, so start from a clean controller and let the normal attach
        // loop recreate only what the nodes currently advertise.
        self.cleanup_stale_vhci();

        let addr: SocketAddr = self.cfg.listen.parse().context("invalid listen address")?;
        let listener = TcpListener::bind(addr)
            .with_context(|| format!("cannot listen for nodes on {addr}"))?;
        listener.set_nonblocking(true)?;
        let bound = listener.local_addr().unwrap_or(addr);
        tracing::info!(
            listen = %bound,
            auto_approve = self.auto_approve(),
            auto_attach = self.cfg.auto_attach,
            "usbflow receive control listener ready"
        );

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
            tracing::info!(url = %format!("http://{web_addr}/"), "client dashboard");
        }

        let attach = {
            let this = Arc::clone(&self);
            let shutdown = Arc::clone(&self.shutdown);
            thread::Builder::new()
                .name("usbflow-client-attach".into())
                .spawn(move || {
                    while !shutdown.load(Ordering::Relaxed) {
                        this.reconcile_attachments();
                        thread::sleep(ATTACH_TICK);
                    }
                    this.join_attach_workers();
                })?
        };

        let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
        while !self.shutdown.load(Ordering::Relaxed) {
            workers.retain(|handle| !handle.is_finished());
            match listener.accept() {
                Ok((stream, peer)) => {
                    if workers.len() >= MAX_NODE_CONNECTIONS {
                        tracing::warn!(%peer, "control connection limit reached");
                        drop(stream);
                        continue;
                    }
                    let this = Arc::clone(&self);
                    match thread::Builder::new()
                        .name(format!("usbflow-node-{peer}"))
                        .spawn(move || this.handle_node(stream, peer))
                    {
                        Ok(handle) => workers.push(handle),
                        Err(err) => tracing::warn!(error = %err, "cannot spawn node handler"),
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    tracing::warn!(error = %err, "control accept failed");
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }

        tracing::info!("stopping client; detaching devices");
        // Wait for the attach loop to leave any in-progress import before
        // detaching, otherwise a late attachment can survive shutdown.
        let _ = attach.join();
        self.detach_all();
        for handle in workers {
            let _ = handle.join();
        }
        Ok(())
    }

    fn install_signals(&self) -> Result<()> {
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register(sig, Arc::clone(&self.shutdown))
                .context("cannot install signal handler")?;
        }
        Ok(())
    }

    fn cleanup_stale_vhci(&self) {
        let records: BTreeMap<String, AttachmentRecord> = self.state().attachments.clone();
        if records.is_empty() {
            return;
        }
        let ports = match crate::vhci::Vhci::ensure(&self.sys_root, self.cfg.modprobe)
            .and_then(|vhci| vhci.ports())
        {
            Ok(ports) => ports,
            Err(err) => {
                tracing::warn!(error = %err, "cannot inspect vhci ports at startup");
                return;
            }
        };
        let mut detached = 0u32;
        let mut retained: BTreeMap<String, AttachmentRecord> = BTreeMap::new();
        for (key, record) in &records {
            let Some(port) = ports.iter().find(|port| port.port == record.vhci_port) else {
                continue;
            };
            if port.is_free() {
                continue;
            }
            if port.is_used() {
                let matches = (record.devid == 0 || port.devid == record.devid)
                    && (record.sockfd == 0 || port.sockfd == record.sockfd)
                    && (record.busid.is_empty() || port.busid == record.busid);
                if !matches {
                    tracing::warn!(
                        %key,
                        port = record.vhci_port,
                        "recorded vhci port now belongs to another device; leaving it alone"
                    );
                    retained.insert(key.clone(), record.clone());
                    continue;
                }
            }
            match crate::client::detach(port.port, &self.sys_root, self.cfg.modprobe) {
                Ok(()) => detached += 1,
                Err(err) => {
                    tracing::warn!(
                        %key,
                        port = port.port,
                        status = port.status_name(),
                        error = %err,
                        "cannot detach stale vhci port"
                    );
                    retained.insert(key.clone(), record.clone());
                }
            }
        }
        {
            let mut state = self.state();
            state.attachments = retained;
        }
        if let Err(err) = self.save_state() {
            tracing::warn!(error = %err, "cannot save client state after startup cleanup");
        }
        if detached > 0 {
            tracing::info!(
                detached,
                "detached vhci devices left over from a previous run"
            );
        }
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ClientState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn auto_approve(&self) -> bool {
        self.state().auto_approve.unwrap_or(self.cfg.auto_approve)
    }

    fn save_state(&self) -> Result<()> {
        // Hold the state lock across the atomic write so concurrent saves
        // cannot reorder an older snapshot over a newer one.
        let state = self.state();
        save(&self.cfg.state_file, &*state)
    }

    fn remember_attachment(&self, key: &str, slot: &Slot) {
        if !slot.owns_port() {
            return;
        }
        {
            let mut state = self.state();
            state.attachments.insert(
                key.to_string(),
                AttachmentRecord {
                    vhci_port: slot.vhci_port,
                    busid: slot.busid.clone(),
                    devid: slot.devid,
                    sockfd: slot.sockfd,
                },
            );
        }
        if let Err(err) = self.save_state() {
            tracing::warn!(%key, error = %err, "cannot persist attachment record");
        }
    }

    fn forget_attachment(&self, key: &str) {
        let removed = {
            let mut state = self.state();
            state.attachments.remove(key).is_some()
        };
        if removed {
            if let Err(err) = self.save_state() {
                tracing::warn!(%key, error = %err, "cannot persist attachment removal");
            }
        }
    }

    fn is_approved(&self, node_id: &str) -> bool {
        let state = self.state();
        !state.rejected.contains(node_id)
            && (state.approved.contains(node_id)
                || state.auto_approve.unwrap_or(self.cfg.auto_approve))
    }

    // ---------------------------------------------------------------- control

    fn handle_node(self: Arc<Self>, stream: TcpStream, peer: SocketAddr) {
        if let Err(err) = self.handle_node_inner(stream, peer) {
            tracing::debug!(%peer, error = %err, "node connection ended");
        }
    }

    fn handle_node_inner(&self, mut stream: TcpStream, peer: SocketAddr) -> Result<()> {
        stream
            .set_read_timeout(Some(Duration::from_secs(self.cfg.handshake_timeout_secs)))
            .ok();
        stream
            .set_write_timeout(Some(Duration::from_secs(self.cfg.handshake_timeout_secs)))
            .ok();
        match auth::server_handshake(&mut stream, true, Some(&self.token)) {
            Ok(FirstPacket::Authenticated) => {}
            Ok(FirstPacket::Op(_)) => anyhow::bail!("node did not authenticate"),
            Err(err) => return Err(err).context("node authentication failed"),
        }
        tracing::info!(%peer, "node authenticated");

        let writer = stream.try_clone().context("cannot clone control socket")?;
        let link = Arc::new(NodeLink {
            writer: Mutex::new(writer),
        });
        let mut reader = JsonStream::new(stream);
        let mut node_id: Option<String> = None;
        let mut generation = 0u64;
        let result = self.control_loop(&mut reader, &link, peer, &mut node_id, &mut generation);
        if let Some(id) = &node_id {
            self.mark_disconnected(id, generation);
        }
        result
    }

    fn control_loop(
        &self,
        reader: &mut JsonStream,
        link: &Arc<NodeLink>,
        peer: SocketAddr,
        node_id: &mut Option<String>,
        generation: &mut u64,
    ) -> Result<()> {
        // Nodes ping every 2 s. If no message arrives for this long the TCP
        // connection is half-open and the node should be considered gone.
        let watchdog = Duration::from_secs(self.cfg.handshake_timeout_secs.max(6));
        let mut last_rx = Instant::now();
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return Ok(());
            }
            let received = reader.recv::<NodeMsg>(Duration::from_millis(500));
            if matches!(&received, Ok(Some(_))) {
                last_rx = Instant::now();
            }
            match received {
                Ok(Some(NodeMsg::Hello {
                    node_id: id,
                    name,
                    version,
                    usbip_port,
                    advertise,
                    ports,
                })) => {
                    if self.cfg.self_id.as_deref() == Some(id.as_str()) {
                        tracing::warn!(%peer, %id, "rejecting self control link");
                        link.send(&ClientMsg::Welcome {
                            approved: false,
                            message: Some("rejecting self control link".into()),
                        })?;
                        thread::sleep(Duration::from_millis(50));
                        return Ok(());
                    }
                    let gen = self.register(
                        id.clone(),
                        name,
                        version,
                        usbip_port,
                        advertise,
                        peer,
                        ports,
                        Arc::clone(link),
                    );
                    *generation = gen;
                    *node_id = Some(id.clone());

                    if self.state().rejected.contains(&id) {
                        link.send(&ClientMsg::Welcome {
                            approved: false,
                            message: Some("rejected by this client".into()),
                        })?;
                        self.bump();
                        thread::sleep(Duration::from_millis(50));
                        return Ok(());
                    }
                    let approved = self.is_approved(&id);
                    link.send(&ClientMsg::Welcome {
                        approved,
                        message: if approved {
                            None
                        } else {
                            Some("waiting for approval in the client dashboard".into())
                        },
                    })?;
                    tracing::info!(%peer, %id, approved, "node registered");
                    self.bump();
                }
                Ok(Some(NodeMsg::State { ports, .. })) => {
                    let Some(id) = node_id.as_ref() else {
                        anyhow::bail!("node sent state before hello");
                    };
                    if !self.update_state(id, *generation, ports) {
                        tracing::info!(%peer, %id, "superseded by a newer node connection");
                        return Ok(());
                    }
                }
                Ok(Some(NodeMsg::Ping { ts })) => {
                    link.send(&ClientMsg::Pong { ts })?;
                    if let Some(id) = node_id.as_ref() {
                        self.touch(id, *generation);
                    }
                }
                Ok(None) => {
                    if last_rx.elapsed() >= watchdog {
                        anyhow::bail!("node control connection timed out");
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        node_id: String,
        name: String,
        version: String,
        usbip_port: u16,
        advertise: Option<String>,
        peer: SocketAddr,
        ports: Vec<PortState>,
        link: Arc<NodeLink>,
    ) -> u64 {
        let mut nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        let generation = nodes
            .get(&node_id)
            .map(|record| record.generation + 1)
            .unwrap_or(1);
        if let Some(old) = nodes.get(&node_id) {
            if let Some(old_link) = &old.link {
                // A node that repeats `hello` on the same connection must not
                // close itself; only supersede a link from another connection.
                if !Arc::ptr_eq(old_link, &link) {
                    old_link.shutdown();
                }
            }
        }
        nodes.insert(
            node_id.clone(),
            NodeRecord {
                node_id,
                name,
                version,
                usbip_port,
                advertise,
                peer,
                connected: true,
                last_seen: Instant::now(),
                disconnected_at: None,
                ports,
                link: Some(link),
                generation,
            },
        );
        self.bump();
        generation
    }

    fn update_state(&self, node_id: &str, generation: u64, ports: Vec<PortState>) -> bool {
        let mut nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = nodes.get_mut(node_id) else {
            return false;
        };
        if record.generation != generation {
            return false;
        }
        record.ports = ports;
        record.last_seen = Instant::now();
        record.connected = true;
        record.disconnected_at = None;
        drop(nodes);
        self.bump();
        true
    }

    fn touch(&self, node_id: &str, generation: u64) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = nodes.get_mut(node_id) {
            if record.generation == generation {
                record.last_seen = Instant::now();
            }
        }
    }

    fn mark_disconnected(&self, node_id: &str, generation: u64) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = nodes.get_mut(node_id) {
            if record.generation == generation {
                record.connected = false;
                record.link = None;
                record.disconnected_at = Some(Instant::now());
            }
        }
        self.bump();
    }

    // -------------------------------------------------------------- attach

    fn reconcile_attachments(self: &Arc<Self>) {
        if !self.cfg.auto_attach || self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        self.reap_attach_workers();
        let now = Instant::now();

        // Snapshot the nodes so the attach work runs without holding locks.
        let nodes: Vec<NodeRecord> = {
            let nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
            nodes
                .values()
                .map(|record| NodeRecord {
                    node_id: record.node_id.clone(),
                    name: record.name.clone(),
                    version: record.version.clone(),
                    usbip_port: record.usbip_port,
                    advertise: record.advertise.clone(),
                    peer: record.peer,
                    connected: record.connected,
                    last_seen: record.last_seen,
                    disconnected_at: record.disconnected_at,
                    ports: record.ports.clone(),
                    link: None,
                    generation: record.generation,
                })
                .collect()
        };

        // A node restart can tear down the kernel USB/IP session while the
        // control channel reconnects. Detect dead vhci ports and re-attach.
        let vhci_ports = crate::vhci::Vhci::ensure(&self.sys_root, self.cfg.modprobe)
            .and_then(|vhci| vhci.ports())
            .unwrap_or_default();
        {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            for (key, slot) in slots.iter_mut() {
                if slot.status != "attached" {
                    continue;
                }
                let alive = vhci_ports.iter().any(|port| {
                    port.port == slot.vhci_port
                        && port.is_used()
                        && port.sockfd != 0
                        && port.busid == slot.busid
                        && (slot.devid == 0 || port.devid == slot.devid)
                        && (slot.sockfd == 0 || port.sockfd == slot.sockfd)
                });
                if !alive {
                    tracing::info!(%key, port = slot.vhci_port, "vhci device vanished; reattaching");
                    slot.status = "error".into();
                    slot.error = Some("vhci device disappeared".into());
                    slot.next_attempt = Some(now);
                    slot.absent_since = None;
                }
            }
        }

        let approved: BTreeSet<String> = {
            let state = self.state();
            let auto = state.auto_approve.unwrap_or(self.cfg.auto_approve);
            nodes
                .iter()
                .filter(|node| {
                    !state.rejected.contains(&node.node_id)
                        && (state.approved.contains(&node.node_id) || auto)
                })
                .map(|node| node.node_id.clone())
                .collect()
        };
        let enabled_nodes: BTreeSet<String> = {
            let state = self.state();
            nodes
                .iter()
                .filter(|node| state.node_enabled(&node.node_id))
                .map(|node| node.node_id.clone())
                .collect()
        };

        let enabled_ports = self.state().enabled_ports.clone();
        let mut desired: BTreeMap<String, (String, PortState, String)> = BTreeMap::new();
        let mut keep: BTreeSet<String> = BTreeSet::new();
        for node in &nodes {
            let node_usable =
                approved.contains(&node.node_id) && enabled_nodes.contains(&node.node_id);
            let recently_offline = !node.connected
                && node
                    .disconnected_at
                    .map(|at| {
                        now.duration_since(at) < Duration::from_secs(self.cfg.offline_grace_secs)
                    })
                    .unwrap_or(false);
            for port in &node.ports {
                let key = ClientState::attachment_key(&node.node_id, &port.busid);
                let port_enabled = enabled_ports
                    .get(&node.node_id)
                    .and_then(|ports| ports.get(&port.busid))
                    .copied()
                    .unwrap_or(true);
                if node_usable && node.connected && port_enabled {
                    keep.insert(key.clone());
                    if let Some(device) = &port.device {
                        let existing = self
                            .slots
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&key)
                            .cloned();
                        let own_attached = existing
                            .as_ref()
                            .map(|slot| {
                                slot.status == "attached" && slot.device_key == device.key()
                            })
                            .unwrap_or(false);
                        if port_ready(port, own_attached) {
                            desired.insert(key, (node.node_id.clone(), port.clone(), device.key()));
                        }
                    }
                } else if recently_offline && port_enabled {
                    // Node is reconnecting; hold its devices during the grace
                    // period so a short control blip does not churn vhci.
                    keep.insert(key);
                }
            }
        }

        // Drop attachments that are no longer wanted.
        let stale: Vec<String> = {
            let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .keys()
                .filter(|key| !keep.contains(*key) && !desired.contains_key(*key))
                .cloned()
                .collect()
        };
        for key in stale {
            self.detach_key(&key);
        }

        let desired_keys: BTreeSet<String> = desired.keys().cloned().collect();
        {
            // A port that came back inside the grace window is no longer
            // absent; clear the timer so a later unplug still gets its grace.
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            for key in &desired_keys {
                if let Some(slot) = slots.get_mut(key) {
                    slot.absent_since = None;
                }
            }
        }
        for (key, (node_id, port, _)) in desired {
            let Some(device) = &port.device else { continue };
            let endpoint = match control::data_endpoint(
                port_advertise(&nodes, &node_id).as_deref(),
                node_peer(&nodes, &node_id),
                node_usbip_port(&nodes, &node_id),
            ) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    self.set_error(&key, format!("{err:#}"));
                    continue;
                }
            };

            let existing = self
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
            if let Some(slot) = &existing {
                if slot.device_key == device.key() {
                    if slot.status != "error" {
                        continue;
                    }
                    if slot.next_attempt.map(|at| at > now).unwrap_or(false) {
                        continue;
                    }
                }
            }
            {
                let mut inflight = self
                    .attach_inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if inflight.contains(&key) {
                    continue;
                }
                inflight.insert(key.clone());
            }

            // Run one attach per port. A slow or unreachable node must not
            // delay a device that just appeared on a different node.
            let requested = existing
                .as_ref()
                .filter(|slot| slot.owns_port())
                .map(|slot| slot.vhci_port);
            let this = Arc::clone(self);
            let worker_key = key.clone();
            let worker_port = port.clone();
            let worker_device_key = device.key();
            let spawned = thread::Builder::new()
                .name(format!("usbflow-attach-{key}"))
                .spawn(move || {
                    this.attach_worker(
                        worker_key,
                        worker_port,
                        worker_device_key,
                        endpoint,
                        existing,
                        requested,
                    );
                });
            match spawned {
                Ok(handle) => self
                    .attach_workers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(handle),
                Err(err) => {
                    self.attach_inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                    tracing::warn!(%key, error = %err, "cannot spawn attach worker");
                }
            }
        }

        // Track ports that briefly disappear so their attachment survives a
        // fast re-enumeration, and detach once the gap is real.
        let vanished: Vec<String> = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            let keys: Vec<String> = slots.keys().cloned().collect();
            for key in keys {
                if desired_keys.contains(&key) {
                    continue;
                }
                if !keep.contains(&key) {
                    continue;
                }
                let Some(slot) = slots.get_mut(&key) else {
                    continue;
                };
                match slot.absent_since {
                    None => slot.absent_since = Some(now),
                    Some(at) if now.duration_since(at) >= ABSENT_GRACE => out.push(key),
                    Some(_) => {}
                }
            }
            out
        };
        for key in vanished {
            self.detach_key(&key);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_worker(
        self: Arc<Self>,
        key: String,
        port: PortState,
        device_key: String,
        endpoint: client::Endpoint,
        existing: Option<Slot>,
        requested: Option<u32>,
    ) {
        if self.shutdown.load(Ordering::Relaxed) {
            self.finish_attach(&key);
            return;
        }
        if let Some(slot) = &existing {
            if !self.detach_slot(&key, slot) {
                self.mark_slot_error(&key, "cannot detach old vhci port".into());
                self.finish_attach(&key);
                return;
            }
            self.forget_attachment(&key);
        }

        let began = Instant::now();
        let timeout = Duration::from_secs(self.cfg.handshake_timeout_secs);
        // The slow network handshake runs without the vhci lock so one
        // unreachable node cannot block another port's attach.
        let imported = match client::prepare_import(
            &endpoint,
            &port.busid,
            Some(&self.token),
            timeout,
            &self.sys_root,
            self.cfg.modprobe,
        ) {
            Ok(imported) => imported,
            Err(err) => {
                self.store_attach_error(&key, &port, device_key, err);
                self.finish_attach(&key);
                self.bump();
                return;
            }
        };
        if self.shutdown.load(Ordering::Relaxed) {
            // Dropping the imported stream closes the USB/IP session.
            drop(imported);
            self.finish_attach(&key);
            return;
        }
        let result = {
            let _guard = self.attach_lock.lock().unwrap_or_else(|e| e.into_inner());
            client::attach_imported(imported, requested, &self.sys_root, self.cfg.modprobe)
        };

        if self.shutdown.load(Ordering::Relaxed) {
            if let Ok(attached) = result {
                let _ = client::detach(attached.port.port, &self.sys_root, self.cfg.modprobe);
            }
            self.finish_attach(&key);
            return;
        }

        let vid_pid = port
            .device
            .as_ref()
            .map(|device| device.vid_pid.clone())
            .unwrap_or_default();
        match result {
            Ok(attached) => {
                let slot = Slot {
                    vhci_port: attached.port.port,
                    busid: attached.port.busid.clone(),
                    devid: attached.port.devid,
                    sockfd: attached.port.sockfd,
                    device_key,
                    vid_pid: vid_pid.clone(),
                    status: "attached".into(),
                    error: None,
                    next_attempt: None,
                    absent_since: None,
                };
                tracing::info!(
                    %key,
                    vhci_port = slot.vhci_port,
                    busid = %port.busid,
                    vid_pid = %vid_pid,
                    elapsed_ms = began.elapsed().as_millis() as u64,
                    "attached node port"
                );
                self.slots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), slot.clone());
                self.remember_attachment(&key, &slot);
            }
            Err(err) => {
                self.store_attach_error(&key, &port, device_key, err);
            }
        }
        self.finish_attach(&key);
        self.bump();
    }

    fn store_attach_error(
        &self,
        key: &str,
        port: &PortState,
        device_key: String,
        err: anyhow::Error,
    ) {
        tracing::warn!(%key, busid = %port.busid, error = %err, "attach failed");
        let vid_pid = port
            .device
            .as_ref()
            .map(|device| device.vid_pid.clone())
            .unwrap_or_default();
        let slot = Slot {
            // A failed attach has no owned vhci port. Keeping the old number
            // here could make a later cleanup detach a port that another
            // attachment has since reused.
            vhci_port: 0,
            busid: String::new(),
            devid: 0,
            sockfd: 0,
            device_key,
            vid_pid,
            status: "error".into(),
            error: Some(format!("{err:#}")),
            next_attempt: Some(Instant::now() + self.cfg.retry()),
            absent_since: None,
        };
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), slot);
    }

    fn finish_attach(&self, key: &str) {
        self.attach_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    fn mark_slot_error(&self, key: &str, error: String) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(key) {
            slot.status = "error".into();
            slot.error = Some(error);
            slot.next_attempt = Some(Instant::now() + self.cfg.retry());
            slot.absent_since = None;
        } else {
            drop(slots);
            self.set_error(key, error);
            return;
        }
        drop(slots);
        self.bump();
    }

    fn reap_attach_workers(&self) {
        let mut workers = self
            .attach_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        workers.retain(|handle| !handle.is_finished());
    }

    fn join_attach_workers(&self) {
        loop {
            let handle = self
                .attach_workers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop();
            match handle {
                Some(handle) => {
                    let _ = handle.join();
                }
                None => break,
            }
        }
    }

    fn detach_key(&self, key: &str) -> bool {
        if self
            .attach_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
        {
            // The attach worker owns this key right now. Let it finish first;
            // the next reconcile pass will detach the result if it is stale.
            return false;
        }
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned();
        let Some(slot) = slot else {
            self.forget_attachment(key);
            return true;
        };
        if !self.detach_slot(key, &slot) {
            return false;
        }
        let removed = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let same = slots
                .get(key)
                .map(|current| {
                    current.vhci_port == slot.vhci_port && current.device_key == slot.device_key
                })
                .unwrap_or(false);
            if same {
                slots.remove(key);
            }
            same
        };
        if removed {
            self.forget_attachment(key);
        }
        true
    }

    fn detach_slot(&self, key: &str, slot: &Slot) -> bool {
        if !slot.owns_port() {
            return true;
        }
        // The vhci port number can be reused by another node attachment. Only
        // detach it when it is still the device this slot owns. A port in
        // ERROR/NOTASSIGNED state has no active device and is safe to clear.
        let current = match crate::vhci::Vhci::ensure(&self.sys_root, self.cfg.modprobe)
            .and_then(|vhci| vhci.ports())
        {
            Ok(ports) => ports.into_iter().find(|port| port.port == slot.vhci_port),
            Err(err) => {
                tracing::warn!(
                    %key,
                    port = slot.vhci_port,
                    error = %err,
                    "cannot inspect vhci port before detach"
                );
                return false;
            }
        };
        match current {
            None => return true,
            Some(port) if port.is_free() => return true,
            Some(port) if port.is_used() => {
                let unknown = slot.devid == 0 && slot.sockfd == 0;
                let reused = port.busid != slot.busid
                    || (slot.devid != 0 && port.devid != slot.devid)
                    || (slot.sockfd != 0 && port.sockfd != slot.sockfd);
                if unknown || reused {
                    tracing::warn!(
                        %key,
                        port = slot.vhci_port,
                        expected_devid = slot.devid,
                        actual_devid = port.devid,
                        "vhci port was reused by another attachment; not detaching"
                    );
                    return true;
                }
            }
            Some(_) => {}
        }
        match client::detach(slot.vhci_port, &self.sys_root, self.cfg.modprobe) {
            Ok(()) => {
                tracing::info!(%key, port = slot.vhci_port, "detached node port");
                true
            }
            Err(err) => {
                tracing::debug!(
                    %key,
                    port = slot.vhci_port,
                    error = %err,
                    "detach skipped"
                );
                false
            }
        }
    }

    fn detach_all(&self) {
        let keys: Vec<String> = {
            let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.keys().cloned().collect()
        };
        for key in keys {
            let _ = self.detach_key(&key);
        }
    }

    fn set_error(&self, key: &str, error: String) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots.entry(key.to_string()).or_insert_with(|| Slot {
            vhci_port: 0,
            busid: String::new(),
            devid: 0,
            sockfd: 0,
            device_key: String::new(),
            vid_pid: String::new(),
            status: "error".into(),
            error: None,
            next_attempt: None,
            absent_since: None,
        });
        slot.status = "error".into();
        slot.error = Some(error);
    }

    // ------------------------------------------------------------------ web

    pub(crate) fn view_value(&self) -> serde_json::Value {
        serde_json::to_value(self.view()).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn view(&self) -> ClientView {
        let state = self.state();
        let nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let auto_approve = state.auto_approve.unwrap_or(self.cfg.auto_approve);
        let views = nodes
            .values()
            .map(|node| {
                let status = if state.rejected.contains(&node.node_id) {
                    "rejected"
                } else if state.approved.contains(&node.node_id) || auto_approve {
                    "approved"
                } else if node.connected {
                    "pending"
                } else {
                    "offline"
                };
                let ports = node
                    .ports
                    .iter()
                    .map(|port| {
                        let key = ClientState::attachment_key(&node.node_id, &port.busid);
                        PortView {
                            port: port.clone(),
                            client_enabled: state.port_enabled(&node.node_id, &port.busid),
                            attachment: slots.get(&key).map(|slot| AttachmentView {
                                vhci_port: slot.vhci_port,
                                status: slot.status.clone(),
                                error: slot.error.clone(),
                                device_key: slot.device_key.clone(),
                                vid_pid: slot.vid_pid.clone(),
                            }),
                        }
                    })
                    .collect();
                NodeView {
                    node_id: node.node_id.clone(),
                    name: node.name.clone(),
                    version: node.version.clone(),
                    peer: node.peer.to_string(),
                    connected: node.connected,
                    status: status.into(),
                    enabled: state.node_enabled(&node.node_id),
                    last_seen_secs: node.last_seen.elapsed().as_secs(),
                    ports,
                }
            })
            .collect();
        ClientView {
            auto_approve,
            nodes: views,
        }
    }

    pub(crate) fn handle_http(&self, req: &Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => Response::html(include_str!("../web/client.html")),
            ("GET", "/api/state") => Response::json(&self.view()),
            ("POST", "/api/nodes") => {
                #[derive(Deserialize)]
                struct Body {
                    node_id: String,
                    action: String,
                }
                let body = match req.json::<Body>() {
                    Ok(body) => body,
                    Err(err) => return Response::error(400, format!("{err:#}")),
                };
                match self.node_action(&body.node_id, &body.action) {
                    Ok(()) => Response::json(&serde_json::json!({ "ok": true })),
                    Err(err) => Response::error(400, format!("{err:#}")),
                }
            }
            ("POST", "/api/ports") => {
                #[derive(Deserialize)]
                struct Body {
                    node_id: String,
                    busid: String,
                    enabled: bool,
                }
                let body = match req.json::<Body>() {
                    Ok(body) => body,
                    Err(err) => return Response::error(400, format!("{err:#}")),
                };
                {
                    let mut state = self.state();
                    state.set_port_enabled(&body.node_id, &body.busid, body.enabled);
                }
                if !body.enabled {
                    let key = ClientState::attachment_key(&body.node_id, &body.busid);
                    self.detach_key(&key);
                }
                if let Err(err) = self.save_state() {
                    return Response::error(500, format!("{err:#}"));
                }
                self.bump();
                Response::json(&serde_json::json!({ "ok": true }))
            }
            ("POST", "/api/settings") => {
                #[derive(Deserialize)]
                struct Body {
                    auto_approve: bool,
                }
                let body = match req.json::<Body>() {
                    Ok(body) => body,
                    Err(err) => return Response::error(400, format!("{err:#}")),
                };
                self.state().auto_approve = Some(body.auto_approve);
                if let Err(err) = self.save_state() {
                    return Response::error(500, format!("{err:#}"));
                }
                self.bump();
                Response::json(&serde_json::json!({ "ok": true }))
            }
            _ => Response::error(404, "not found"),
        }
    }

    fn node_action(&self, node_id: &str, action: &str) -> Result<()> {
        match action {
            "approve" => {
                {
                    let mut state = self.state();
                    state.approved.insert(node_id.to_string());
                    state.rejected.remove(node_id);
                    state.enabled_nodes.insert(node_id.to_string(), true);
                }
                self.save_state()?;
                self.welcome(node_id, true, None);
                tracing::info!(%node_id, "node approved");
            }
            "reject" => {
                {
                    let mut state = self.state();
                    state.approved.remove(node_id);
                    state.rejected.insert(node_id.to_string());
                }
                self.save_state()?;
                self.welcome(node_id, false, Some("rejected by this client".into()));
                tracing::info!(%node_id, "node rejected");
            }
            "enable" | "disable" => {
                let enabled = action == "enable";
                self.state()
                    .enabled_nodes
                    .insert(node_id.to_string(), enabled);
                self.save_state()?;
                if !enabled {
                    self.detach_node(node_id);
                }
            }
            "detach" => self.detach_node(node_id),
            other => anyhow::bail!("unknown action {other:?}"),
        }
        self.bump();
        Ok(())
    }

    fn welcome(&self, node_id: &str, approved: bool, message: Option<String>) {
        let link = {
            let nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
            nodes.get(node_id).and_then(|record| record.link.clone())
        };
        if let Some(link) = link {
            let _ = link.send(&ClientMsg::Welcome { approved, message });
        }
    }

    fn detach_node(&self, node_id: &str) {
        let prefix = format!("{node_id}/");
        let keys: Vec<String> = {
            let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect()
        };
        for key in keys {
            let _ = self.detach_key(&key);
        }
    }
}

fn port_advertise(nodes: &[NodeRecord], node_id: &str) -> Option<String> {
    nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .and_then(|node| node.advertise.clone())
}

fn node_peer(nodes: &[NodeRecord], node_id: &str) -> std::net::IpAddr {
    nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .map(|node| node.peer.ip())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}

fn node_usbip_port(nodes: &[NodeRecord], node_id: &str) -> u16 {
    nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .map(|node| node.usbip_port)
        .unwrap_or(3240)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::DeviceSnapshot;

    fn device() -> DeviceSnapshot {
        DeviceSnapshot {
            busid: "1-2".into(),
            vid: 0x046d,
            pid: 0xc077,
            vid_pid: "046d:c077".into(),
            product: None,
            manufacturer: None,
            serial: None,
            speed: "high-speed".into(),
            busnum: 1,
            devnum: 7,
            interfaces: 1,
            is_hub: false,
        }
    }

    fn port(exported: bool, in_use: bool, is_hub: bool) -> PortState {
        PortState {
            busid: "1-2".into(),
            enabled: true,
            present: true,
            exported,
            in_use,
            is_hub,
            device: Some(device()),
            error: None,
            updated_at: 0,
        }
    }

    #[test]
    fn only_exported_ports_are_attachable() {
        assert!(!port_ready(&port(false, false, false), false));
        assert!(port_ready(&port(true, false, false), false));
        assert!(!port_ready(&port(true, false, true), false));
    }

    #[test]
    fn a_busy_port_is_only_attachable_when_we_own_it() {
        assert!(!port_ready(&port(true, true, false), false));
        assert!(port_ready(&port(true, true, false), true));
    }

    #[test]
    fn config_change_clears_runtime_auto_approve_override() {
        let mut state = ClientState {
            auto_approve: Some(false),
            config_auto_approve: Some(true),
            ..ClientState::default()
        };
        assert!(!apply_config_auto_approve(&mut state, true));
        assert_eq!(state.auto_approve, Some(false));
        assert!(apply_config_auto_approve(&mut state, false));
        assert_eq!(state.auto_approve, None);
        assert_eq!(state.config_auto_approve, Some(false));
    }

    #[test]
    fn vhci_port_zero_attachment_is_owned_but_error_slot_is_not() {
        let mut slot = Slot {
            vhci_port: 0,
            busid: "3-1".into(),
            devid: 0x0001_0003,
            sockfd: 9,
            device_key: "1-2:0627:0001:3:1:high-speed".into(),
            vid_pid: "0627:0001".into(),
            status: "attached".into(),
            error: None,
            next_attempt: None,
            absent_since: None,
        };
        assert!(slot.owns_port());
        slot.busid.clear();
        slot.status = "error".into();
        assert!(!slot.owns_port());
    }
}
