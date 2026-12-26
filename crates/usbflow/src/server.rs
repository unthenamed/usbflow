//! USB/IP server daemon logic.
//!
//! A `Server` owns the TCP listener, the device ACL, the export bookkeeping and
//! the kernel handoff. Each accepted connection gets a thread; USB/IP is a
//! low-rate control protocol, so this is plenty (the actual USB traffic never
//! touches userspace).

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use usbip_proto::{
    self, ExportableDevice, OP_REP_DEVLIST, OP_REQ_DEVLIST, OP_REQ_IMPORT, SDEV_ST_ERROR,
    SDEV_ST_USED, ST_DEV_BUSY, ST_DEV_ERR, ST_ERROR, ST_NA, ST_NODEV, USBIP_VERSION,
};

use crate::auth::{self, FirstPacket};
use crate::config::Config;
use crate::export;
use crate::state::{now_epoch, ExportRecord, StateStore};
use crate::sysfs::{is_safe_busid, Sysfs, USBIP_HOST_DRIVER};
use crate::system;

#[derive(Debug, Default)]
pub struct Stats {
    pub connections: AtomicU64,
    pub imports: AtomicU64,
    pub auth_failures: AtomicU64,
    pub errors: AtomicU64,
    pub active: AtomicUsize,
}

#[derive(Debug, Clone)]
struct Session {
    id: u64,
    peer: SocketAddr,
    started: Instant,
}

/// Extra, dynamically evaluated export policy. The node daemon uses this to
/// expose only the USB ports the user selected, without rewriting the static
/// USB/IP config on every change.
pub type DeviceFilter = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub struct Server {
    cfg: Config,
    sysfs: Sysfs,
    token: Option<String>,
    state: Mutex<StateStore>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Serializes sysfs bind/unbind/handoff operations.
    device_ops: Mutex<()>,
    filter: Option<DeviceFilter>,
    pub stats: Stats,
    shutdown: Arc<AtomicBool>,
    next_session_id: AtomicU64,
}

impl Server {
    pub fn new(cfg: Config) -> Result<Arc<Self>> {
        Self::new_with_filter(cfg, None)
    }

    pub fn new_with_filter(cfg: Config, filter: Option<DeviceFilter>) -> Result<Arc<Self>> {
        cfg.validate()?;
        let sysfs = Sysfs::new();
        if !system::sysfs_available() {
            bail!("/sys/bus/usb is missing: this daemon needs Linux sysfs and root privileges");
        }
        if !system::is_root() {
            bail!("usbflow must run as root to bind USB devices and write sysfs attributes");
        }
        if !sysfs.usbip_host_dir().is_dir() && !system::ensure_module("usbip-host", cfg.modprobe)? {
            bail!(
                "usbip-host is not available; install/load the kernel usbip modules \
                 (`modprobe usbip-host`; usbflow does not need the usbip CLI package)"
            );
        }
        if !sysfs.usbip_host_dir().is_dir() {
            bail!("usbip-host driver did not appear under /sys/bus/usb/drivers");
        }

        let token = cfg.auth_token()?;
        let state = StateStore::load(cfg.state_file.as_deref())?;
        let server = Arc::new(Self {
            cfg,
            sysfs,
            token,
            state: Mutex::new(state),
            sessions: Mutex::new(HashMap::new()),
            device_ops: Mutex::new(()),
            filter,
            stats: Stats::default(),
            shutdown: Arc::new(AtomicBool::new(false)),
            next_session_id: AtomicU64::new(1),
        });
        server.reconcile_state();
        server.preload_exports()?;
        Ok(server)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Bind devices listed in `export = [...]`.
    fn preload_exports(&self) -> Result<()> {
        for busid in &self.cfg.export {
            if !is_safe_busid(busid) {
                tracing::warn!(busid, "ignoring invalid busid in `export`");
                continue;
            }
            let Some(dev) = self.sysfs.find(busid)? else {
                tracing::warn!(busid, "device listed in `export` is not present");
                continue;
            };
            if dev.is_virtual() || dev.device.b_device_class == 0x09 {
                tracing::warn!(busid, "refusing to pre-export a virtual device or hub");
                continue;
            }
            if !self.cfg.allows_device(&dev.device.busid, &dev.vid_pid()) {
                tracing::warn!(busid, "device listed in `export` is not allowed by ACL");
                continue;
            }
            if !self.device_allowed(&dev.device.busid, &dev.vid_pid()) {
                tracing::warn!(
                    busid,
                    "device listed in `export` is not selected for export"
                );
                continue;
            }
            if dev.is_exported() {
                tracing::info!(busid, "already exported");
                continue;
            }
            let _guard = self.device_ops.lock().unwrap_or_else(|e| e.into_inner());
            match export::bind(
                &self.sysfs,
                busid,
                self.cfg.modprobe,
                self.cfg.auto_authorize,
            ) {
                Ok(info) => {
                    let record = ExportRecord {
                        original_driver: info.original_driver.clone(),
                        managed: !info.already_bound,
                        exported_at: now_epoch(),
                    };
                    if let Ok(mut state) = self.state.lock() {
                        if let Err(err) = state.insert(busid.clone(), record) {
                            tracing::warn!(busid, error = %err, "cannot persist export state");
                        }
                    }
                    tracing::info!(busid, driver = ?info.original_driver, "pre-exported device");
                }
                Err(err) => {
                    tracing::error!(busid, error = %err, "cannot pre-export device");
                }
            }
        }
        Ok(())
    }

    /// Drop state entries for devices that are no longer exported.
    fn reconcile_state(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entries: Vec<(String, ExportRecord)> = state
            .entries()
            .map(|(busid, rec)| (busid.clone(), rec.clone()))
            .collect();
        for (busid, rec) in entries {
            let still_exported = self
                .sysfs
                .find(&busid)
                .ok()
                .flatten()
                .map(|d| d.is_exported())
                .unwrap_or(false);
            if !still_exported {
                tracing::debug!(busid, managed = rec.managed, "dropping stale state entry");
                let _ = state.remove(&busid);
            } else if !rec.managed {
                tracing::info!(busid, "device already exported by someone else");
            }
        }
    }

    /// Run the accept loop until SIGINT/SIGTERM.
    pub fn run(self: Arc<Self>) -> Result<()> {
        self.install_signal_handlers()?;
        let shutdown = Arc::clone(&self.shutdown);
        self.run_with_shutdown(shutdown)
    }

    /// Run the accept loop until `shutdown` is set. Used by the node daemon,
    /// which owns signal handling and also runs control/web services.
    pub fn run_with_shutdown(self: Arc<Self>, shutdown: Arc<AtomicBool>) -> Result<()> {
        let addr = self.cfg.listen_addr()?;
        let listener =
            TcpListener::bind(addr).with_context(|| format!("cannot listen on {addr}"))?;
        listener.set_nonblocking(true)?;
        let bound = listener.local_addr().unwrap_or(addr);

        tracing::info!(
            listen = %bound,
            allow = ?self.cfg.allow,
            auto_bind = self.cfg.auto_bind,
            auto_unbind = self.cfg.auto_unbind,
            auth_required = self.cfg.auth.required,
            "usbflow USB/IP server ready"
        );
        if !self.cfg.auth.required && !bound.ip().is_loopback() {
            tracing::warn!(
                "listening on a non-loopback address without authentication; \
                 restrict the port to WireGuard/Tailscale/firewall"
            );
        }

        while !shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    self.stats.connections.fetch_add(1, Ordering::Relaxed);
                    let active = self.stats.active.fetch_add(1, Ordering::Relaxed) + 1;
                    if active > self.cfg.max_sessions {
                        self.stats.active.fetch_sub(1, Ordering::Relaxed);
                        tracing::warn!(%peer, active, "connection limit reached");
                        continue;
                    }
                    let this = Arc::clone(&self);
                    let spawned = thread::Builder::new()
                        .name(format!("usbflow-{peer}"))
                        .spawn(move || {
                            let _guard = ActiveGuard(&this.stats.active);
                            if let Err(err) = this.handle_connection(stream, peer) {
                                tracing::warn!(%peer, error = %err, "connection failed");
                            }
                        });
                    if let Err(err) = spawned {
                        self.stats.active.fetch_sub(1, Ordering::Relaxed);
                        tracing::error!(error = %err, "cannot spawn connection thread");
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %err, "accept failed");
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }

        tracing::info!("shutting down USB/IP server");
        self.shutdown_all();
        Ok(())
    }

    fn device_allowed(&self, busid: &str, vid_pid: &str) -> bool {
        self.cfg.allows_device(busid, vid_pid)
            && self
                .filter
                .as_ref()
                .map(|filter| filter(busid, vid_pid))
                .unwrap_or(true)
    }

    fn handle_connection(self: &Arc<Self>, mut stream: TcpStream, peer: SocketAddr) -> Result<()> {
        stream.set_nodelay(true).ok();
        let timeout = Duration::from_secs(self.cfg.handshake_timeout_secs);
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();

        let first = match auth::server_handshake(
            &mut stream,
            self.cfg.auth.required,
            self.token.as_deref(),
        ) {
            Ok(first) => first,
            Err(err) => {
                if err.to_string().contains("authentication") {
                    self.stats.auth_failures.fetch_add(1, Ordering::Relaxed);
                }
                return Err(err);
            }
        };

        let header = match first {
            FirstPacket::Op(header) => header,
            FirstPacket::Authenticated => {
                usbip_proto::recv_op(&mut stream).context("reading USB/IP header")?
            }
        };

        if header.version != USBIP_VERSION {
            tracing::warn!(
                %peer,
                version = format_args!("{:#06x}", header.version),
                expected = format_args!("{USBIP_VERSION:#06x}"),
                "unsupported USB/IP protocol version"
            );
            usbip_proto::send_op(&mut stream, header.reply_code(), ST_NA)?;
            stream.flush().ok();
            return Ok(());
        }

        match header.code {
            OP_REQ_DEVLIST => self.handle_devlist(&mut stream, peer),
            OP_REQ_IMPORT => self.handle_import_request(&mut stream, peer),
            other => {
                tracing::debug!(%peer, code = format_args!("{other:#06x}"), "unsupported op");
                usbip_proto::send_op(&mut stream, header.reply_code(), ST_NA)?;
                stream.flush().ok();
                Ok(())
            }
        }
    }

    fn handle_devlist(&self, stream: &mut TcpStream, peer: SocketAddr) -> Result<()> {
        match self.exportable_devices() {
            Ok(devices) => {
                tracing::debug!(%peer, count = devices.len(), "sending device list");
                usbip_proto::send_devlist(stream, &devices)?;
                stream.flush().ok();
                Ok(())
            }
            Err(err) => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                let _ = usbip_proto::send_op(stream, OP_REP_DEVLIST, ST_ERROR);
                Err(err)
            }
        }
    }

    fn exportable_devices(&self) -> Result<Vec<ExportableDevice>> {
        let mut out = Vec::new();
        for dev in self.sysfs.devices()? {
            if dev.device.b_device_class == 0x09 || dev.is_virtual() {
                continue; // never export hubs or local vhci devices
            }
            if !self.device_allowed(&dev.device.busid, &dev.vid_pid()) {
                continue;
            }
            if dev.is_exported() {
                if dev.usbip_status == Some(SDEV_ST_ERROR) {
                    tracing::debug!(busid = %dev.device.busid, "skipping errored export");
                    continue;
                }
                // Hide devices that another client is currently using, like
                // the reference usbipd does.
                if dev.is_in_use() {
                    continue;
                }
                out.push(ExportableDevice {
                    device: dev.device.clone(),
                    interfaces: dev.interfaces.clone(),
                });
            } else if self.cfg.auto_bind {
                out.push(ExportableDevice {
                    device: dev.device.clone(),
                    interfaces: dev.interfaces.clone(),
                });
            }
        }
        Ok(out)
    }

    fn handle_import_request(
        self: &Arc<Self>,
        stream: &mut TcpStream,
        peer: SocketAddr,
    ) -> Result<()> {
        let busid = usbip_proto::recv_busid(stream).context("reading import request")?;
        if !is_safe_busid(&busid) {
            tracing::warn!(%peer, busid, "invalid busid in import request");
            usbip_proto::send_import_error(stream, ST_NODEV)?;
            stream.flush().ok();
            return Ok(());
        }

        let Some(dev) = self.sysfs.find(&busid)? else {
            tracing::info!(%peer, busid, "import request for unknown device");
            usbip_proto::send_import_error(stream, ST_NODEV)?;
            stream.flush().ok();
            return Ok(());
        };

        if !self.device_allowed(&dev.device.busid, &dev.vid_pid()) {
            tracing::warn!(%peer, busid, "import denied by ACL/selection");
            usbip_proto::send_import_error(stream, ST_NODEV)?;
            stream.flush().ok();
            return Ok(());
        }
        if dev.device.b_device_class == 0x09 || dev.is_virtual() {
            tracing::warn!(%peer, busid, "refusing to export a hub or virtual device");
            usbip_proto::send_import_error(stream, ST_NA)?;
            stream.flush().ok();
            return Ok(());
        }

        let _guard = self.device_ops.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::Relaxed) {
            usbip_proto::send_import_error(stream, ST_NA)?;
            stream.flush().ok();
            return Ok(());
        }
        let dev = match self.sysfs.find(&busid)? {
            Some(dev) => dev,
            None => {
                usbip_proto::send_import_error(stream, ST_NODEV)?;
                stream.flush().ok();
                return Ok(());
            }
        };
        // The device on a busid can be replaced between the unlocked check
        // above and taking `device_ops` (replug/mode switch). Re-check the
        // policy and reject hubs/virtual devices on the fresh snapshot.
        if !self.device_allowed(&dev.device.busid, &dev.vid_pid()) {
            tracing::warn!(%peer, busid, "import denied by ACL/selection");
            usbip_proto::send_import_error(stream, ST_NODEV)?;
            stream.flush().ok();
            return Ok(());
        }
        if dev.device.b_device_class == 0x09 || dev.is_virtual() {
            tracing::warn!(%peer, busid, "refusing to export a hub or virtual device");
            usbip_proto::send_import_error(stream, ST_NA)?;
            stream.flush().ok();
            return Ok(());
        }

        if !dev.is_exported() {
            if !self.cfg.auto_bind {
                tracing::info!(
                    %peer,
                    busid,
                    "device is not exported; enable auto_bind or bind it first"
                );
                usbip_proto::send_import_error(stream, ST_NA)?;
                stream.flush().ok();
                return Ok(());
            }
            match export::bind(
                &self.sysfs,
                &busid,
                self.cfg.modprobe,
                self.cfg.auto_authorize,
            ) {
                Ok(info) => {
                    let record = ExportRecord {
                        original_driver: info.original_driver,
                        managed: !info.already_bound,
                        exported_at: now_epoch(),
                    };
                    if let Ok(mut state) = self.state.lock() {
                        if let Err(err) = state.insert(busid.clone(), record) {
                            tracing::warn!(busid, error = %err, "cannot persist export state");
                        }
                    }
                }
                Err(err) => {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(%peer, busid, error = %err, "auto-bind failed");
                    usbip_proto::send_import_error(stream, ST_DEV_ERR)?;
                    stream.flush().ok();
                    return Ok(());
                }
            }
        }

        let Some(mut dev) = self.sysfs.find(&busid)? else {
            usbip_proto::send_import_error(stream, ST_NODEV)?;
            stream.flush().ok();
            return Ok(());
        };
        if dev.is_in_use() {
            tracing::info!(%peer, busid, "device busy");
            usbip_proto::send_import_error(stream, ST_DEV_BUSY)?;
            stream.flush().ok();
            return Ok(());
        }
        if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) || dev.is_virtual() {
            tracing::warn!(%peer, busid, driver = ?dev.driver, "device not bound to usbip-host");
            usbip_proto::send_import_error(stream, ST_NA)?;
            stream.flush().ok();
            return Ok(());
        }

        // Kernel handoff. The kernel takes its own reference to the socket;
        // userspace keeps writing the import reply on the same socket, exactly
        // like the reference usbipd. Clear userspace socket timeouts first:
        // SO_RCVTIMEO would otherwise leak into the kernel data plane and
        // disconnect an idle USB/IP session.
        stream.set_read_timeout(None).ok();
        stream.set_write_timeout(None).ok();
        let sockfd = stream_fd(stream);
        let sockfd_attr = self.sysfs.device_dir(&busid).join("usbip_sockfd");
        if let Err(err) = system::write_sysfs(&sockfd_attr, &sockfd.to_string()) {
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::error!(%peer, busid, error = %err, "kernel refused the socket");
            let status = if self
                .sysfs
                .find(&busid)
                .ok()
                .flatten()
                .map(|d| d.is_in_use())
                .unwrap_or(false)
            {
                ST_DEV_BUSY
            } else {
                ST_DEV_ERR
            };
            usbip_proto::send_import_error(stream, status)?;
            stream.flush().ok();
            return Ok(());
        }

        // Refresh: the kernel may have updated attributes during handoff.
        if let Ok(Some(fresh)) = self.sysfs.find(&busid) {
            dev = fresh;
        }

        // The socket remains shared with the kernel now, but bound the
        // userspace reply write so a peer that stops reading cannot hold the
        // global device lock or leave an untracked bound device forever.
        let reply_timeout = Duration::from_secs(self.cfg.handshake_timeout_secs.min(5));
        stream.set_write_timeout(Some(reply_timeout)).ok();
        let sent = usbip_proto::send_import_reply(stream, &dev.device).and_then(|_| stream.flush());
        stream.set_write_timeout(None).ok();
        if let Err(err) = sent {
            // Undo the handoff so the server is not left with a dead session.
            if let Err(cleanup) = system::write_sysfs(&sockfd_attr, "-1") {
                tracing::error!(
                    %peer,
                    busid,
                    error = %cleanup,
                    "cannot undo failed import handoff"
                );
            }
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            return Err(err).context("sending import reply");
        }

        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.insert(
                busid.clone(),
                Session {
                    id: session_id,
                    peer,
                    started: Instant::now(),
                },
            );
        }
        self.stats.imports.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            %peer,
            busid,
            vid_pid = dev.vid_pid(),
            speed = dev.device.speed_name(),
            "device imported"
        );
        if let Err(err) = self.spawn_session_monitor(busid.clone(), session_id) {
            // Without a monitor the kernel session would stay attached and
            // the device would remain busy forever; undo the handoff.
            tracing::error!(%busid, error = %err, "cannot start session monitor; rolling back import");
            self.remove_session(&busid, session_id);
            if let Err(cleanup) = system::write_sysfs(&sockfd_attr, "-1") {
                tracing::error!(%busid, error = %cleanup, "cannot undo import after monitor failure");
            }
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            if self.cfg.auto_unbind {
                let record = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|state| state.get(&busid).cloned());
                if let Some(record) = record {
                    if record.managed {
                        if let Err(err) =
                            export::unbind(&self.sysfs, &busid, record.original_driver.as_deref())
                        {
                            tracing::warn!(%busid, error = %err, "cannot release device after monitor failure");
                        } else if let Ok(mut state) = self.state.lock() {
                            let _ = state.remove(&busid);
                        }
                    }
                }
            }
            return Err(err);
        }
        drop(_guard);
        Ok(())
    }

    fn spawn_session_monitor(self: &Arc<Self>, busid: String, session_id: u64) -> Result<()> {
        let this = Arc::clone(self);
        let thread_busid = busid.clone();
        thread::Builder::new()
            .name(format!("monitor-{busid}"))
            .spawn(move || this.monitor_session(&thread_busid, session_id))
            .map(|_| ())
            .with_context(|| format!("cannot spawn monitor thread for {busid}"))
    }

    fn monitor_session(&self, busid: &str, session_id: u64) {
        let poll = Duration::from_secs(self.cfg.session_poll_secs);
        let started = Instant::now();
        loop {
            thread::sleep(poll);
            if self.shutdown.load(Ordering::Relaxed) {
                self.remove_session(busid, session_id);
                return;
            }
            let dev = self.sysfs.find(busid).ok().flatten();
            let still_used = dev
                .as_ref()
                .map(|d| d.usbip_status == Some(SDEV_ST_USED))
                .unwrap_or(false);
            if !still_used {
                break;
            }
        }

        // Serialize with imports and other device sysfs operations before
        // deciding the device is idle. A newer session may have replaced ours
        // between the poll loop and here; in that case leave it alone.
        let _guard = self.device_ops.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = self.remove_session(busid, session_id) else {
            tracing::debug!(busid, "old session monitor exiting; a newer session exists");
            return;
        };
        tracing::info!(
            busid,
            peer = %session.peer,
            seconds = started.elapsed().as_secs(),
            "client disconnected"
        );

        if !self.cfg.auto_unbind {
            return;
        }
        let still_used = self
            .sysfs
            .find(busid)
            .ok()
            .flatten()
            .map(|dev| dev.is_in_use())
            .unwrap_or(false);
        if still_used {
            tracing::debug!(busid, "device became busy again; not unbinding");
            return;
        }
        let record = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.get(busid).cloned());
        if let Some(record) = record {
            if record.managed {
                if let Err(err) =
                    export::unbind(&self.sysfs, busid, record.original_driver.as_deref())
                {
                    tracing::warn!(busid, error = %err, "cannot release device");
                } else if let Ok(mut state) = self.state.lock() {
                    let _ = state.remove(busid);
                }
            }
        }
    }

    fn remove_session(&self, busid: &str, session_id: u64) -> Option<Session> {
        let mut sessions = self.sessions.lock().ok()?;
        if sessions.get(busid).map(|s| s.id) == Some(session_id) {
            sessions.remove(busid)
        } else {
            None
        }
    }

    fn shutdown_all(&self) {
        // Serialize with imports that may be in the middle of a kernel
        // handoff; any import still waiting for `device_ops` sees `shutdown`
        // and aborts before binding or handing off a socket.
        let _guard = self.device_ops.lock().unwrap_or_else(|e| e.into_inner());
        if self.cfg.auto_unbind {
            let records: Vec<(String, ExportRecord)> = match self.state.lock() {
                Ok(state) => state
                    .entries()
                    .map(|(busid, rec)| (busid.clone(), rec.clone()))
                    .collect(),
                Err(_) => Vec::new(),
            };
            for (busid, record) in records {
                if !record.managed {
                    continue;
                }
                if let Err(err) =
                    export::unbind(&self.sysfs, &busid, record.original_driver.as_deref())
                {
                    tracing::warn!(busid, error = %err, "cannot release device at shutdown");
                } else if let Ok(mut state) = self.state.lock() {
                    let _ = state.remove(&busid);
                }
            }
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
    }

    fn install_signal_handlers(&self) -> Result<()> {
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register(sig, Arc::clone(&self.shutdown))
                .context("cannot install signal handler")?;
        }
        Ok(())
    }

    pub fn session_snapshot(&self) -> Vec<String> {
        self.sessions
            .lock()
            .map(|sessions| {
                sessions
                    .iter()
                    .map(|(busid, s)| {
                        format!(
                            "{busid} peer={} age={}s",
                            s.peer,
                            s.started.elapsed().as_secs()
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

struct ActiveGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn stream_fd(stream: &TcpStream) -> i32 {
    use std::os::fd::AsRawFd;
    stream.as_raw_fd()
}

/// Utility used by `usbflow check`: show why an import would fail.
pub fn device_exportability(cfg: &Config, sysfs: &Sysfs, busid: &str) -> Result<String> {
    let dev = sysfs
        .find(busid)?
        .with_context(|| format!("device {busid} not found"))?;
    if !cfg.allows_device(&dev.device.busid, &dev.vid_pid()) {
        return Ok("denied by ACL".into());
    }
    if dev.device.b_device_class == 0x09 {
        return Ok("hub (not exportable)".into());
    }
    if dev.is_virtual() {
        return Ok("virtual/local vhci device (not exportable)".into());
    }
    if dev.is_exported() {
        if dev.is_in_use() {
            return Ok("exported and in use".into());
        }
        if dev.usbip_status == Some(SDEV_ST_ERROR) {
            return Ok("exported but kernel reports an error".into());
        }
        return Ok("exported, ready".into());
    }
    if cfg.auto_bind {
        Ok(format!(
            "not exported yet; will bind on import (current driver: {})",
            dev.driver.as_deref().unwrap_or("none")
        ))
    } else {
        Ok(format!(
            "not exported (current driver: {}); run `usbflow bind {busid}` on the server",
            dev.driver.as_deref().unwrap_or("none")
        ))
    }
}
