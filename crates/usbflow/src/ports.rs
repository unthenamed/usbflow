//! Node-side port manager.
//!
//! A node is defined by physical USB ports, not by a particular device. For
//! every selected busid the manager:
//!
//! 1. keeps the busid in `usbip-host/match_busid` even while the port is empty;
//! 2. claims whatever device appears on that port immediately;
//! 3. never restores a local driver while the port is enabled, so a device
//!    that re-enumerates in another mode is exported again without a userspace
//!    bind/unbind cycle.
//!
//! Disabling a port is the only path that restores the normal driver.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::control::{DeviceSnapshot, PortState};
use crate::daemon_state::{load_or_default, now_millis, save, NodeState};
use crate::export;
use crate::sysfs::{is_safe_busid, LocalDevice, Sysfs, USBIP_HOST_DRIVER};
use crate::system;
use crate::usbguard::{DeviceTarget, UsbGuard, UsbguardSnapshot};

const BIND_RETRY: Duration = Duration::from_millis(500);

/// Fast retry window for a freshly appeared device. A device that changes mode
/// can live for only a few hundred milliseconds; one transient bind failure
/// must not make us wait a full half second before trying again.
fn claim_retry_delay(failures: u32) -> Duration {
    match failures {
        0 => Duration::ZERO,
        1..=2 => Duration::from_millis(100),
        3..=5 => Duration::from_millis(250),
        _ => BIND_RETRY,
    }
}

struct Inner {
    state: NodeState,
    errors: BTreeMap<String, String>,
    last_bind: BTreeMap<String, Instant>,
    /// Consecutive claim failures per busid, reset as soon as the port is
    /// empty or the device is owned by usbip-host.
    claim_failures: BTreeMap<String, u32>,
}

pub struct PortManager {
    sysfs: Sysfs,
    state_path: PathBuf,
    modprobe: bool,
    auto_authorize: bool,
    usbguard: UsbGuard,
    usbguard_blocked: Mutex<BTreeSet<String>>,
    ops: Mutex<()>,
    inner: Mutex<Inner>,
    version: AtomicU64,
    stopping: AtomicBool,
}

impl PortManager {
    pub fn new(
        sysfs: Sysfs,
        state_path: PathBuf,
        modprobe: bool,
        auto_authorize: bool,
    ) -> Result<Self> {
        Self::with_usbguard(sysfs, state_path, modprobe, auto_authorize, UsbGuard::new())
    }

    fn with_usbguard(
        sysfs: Sysfs,
        state_path: PathBuf,
        modprobe: bool,
        auto_authorize: bool,
        usbguard: UsbGuard,
    ) -> Result<Self> {
        let state: NodeState = load_or_default(&state_path)?;
        Ok(Self {
            sysfs,
            state_path,
            modprobe,
            auto_authorize,
            usbguard,
            usbguard_blocked: Mutex::new(BTreeSet::new()),
            ops: Mutex::new(()),
            inner: Mutex::new(Inner {
                state,
                errors: BTreeMap::new(),
                last_bind: BTreeMap::new(),
                claim_failures: BTreeMap::new(),
            }),
            version: AtomicU64::new(1),
            stopping: AtomicBool::new(false),
        })
    }

    pub fn sysfs(&self) -> &Sysfs {
        &self.sysfs
    }

    pub fn usbguard(&self) -> &UsbGuard {
        &self.usbguard
    }

    pub fn usbguard_snapshot(&self) -> UsbguardSnapshot {
        self.usbguard.snapshot(self.auto_authorize)
    }

    /// Apply a runtime device policy and remember manual blocks so the export
    /// loop does not immediately re-authorize a device the user blocked.
    pub fn usbguard_apply_device(&self, id: u32, target: &str, permanent: bool) -> Result<()> {
        let action = DeviceTarget::parse(target)?;
        let busid = self.usbguard.device_busid(id)?;
        self.usbguard.apply_device(id, target, permanent)?;
        let mut blocked = self
            .usbguard_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match action {
            DeviceTarget::Allow => {
                if let Some(busid) = busid {
                    blocked.remove(&busid);
                }
            }
            DeviceTarget::Block | DeviceTarget::Reject => {
                if let Some(busid) = busid {
                    blocked.insert(busid);
                }
            }
        }
        Ok(())
    }

    fn is_usbguard_blocked(&self, busid: &str) -> bool {
        self.usbguard_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(busid)
    }

    fn clear_usbguard_block(&self, busid: &str) {
        self.usbguard_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(busid);
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn clients(&self) -> Vec<String> {
        self.lock().state.clients.clone()
    }

    /// Apply the configured peer list on startup while preserving peers
    /// added from the dashboard. Endpoints that came from the previous config
    /// are replaced, so adding/removing `peers` in `peer.toml` takes effect
    /// after restart. Dashboard removals of configured peers are re-applied by
    /// the config on the next start (config remains authoritative).
    pub fn apply_config_clients(&self, configured: Vec<String>) -> Result<()> {
        let mut new_config: Vec<String> = Vec::new();
        for client in &configured {
            if let Ok(endpoint) = crate::client::Endpoint::parse(client) {
                let display = endpoint.display();
                if !new_config.contains(&display) {
                    new_config.push(display);
                }
            }
        }
        let mut dirty = false;
        {
            let mut inner = self.lock();
            let old_config: BTreeSet<String> = inner.state.config_clients.iter().cloned().collect();
            let runtime: Vec<String> = inner
                .state
                .clients
                .iter()
                .filter(|client| !old_config.contains(*client))
                .cloned()
                .collect();
            let mut merged = new_config.clone();
            for client in runtime {
                if !merged.contains(&client) {
                    merged.push(client);
                }
            }
            if inner.state.clients != merged || inner.state.config_clients != new_config {
                inner.state.clients = merged;
                inner.state.config_clients = new_config;
                dirty = true;
            }
        }
        if dirty {
            self.save()?;
            self.bump();
        }
        Ok(())
    }

    pub fn set_clients(&self, clients: Vec<String>) -> Result<()> {
        let mut dirty = false;
        {
            let mut inner = self.lock();
            if inner.state.clients != clients {
                inner.state.clients = clients;
                dirty = true;
            }
        }
        if dirty {
            self.save()?;
            self.bump();
        }
        Ok(())
    }

    pub fn add_client(&self, endpoint: &str) -> Result<()> {
        let endpoint = crate::client::Endpoint::parse(endpoint)
            .with_context(|| format!("invalid client endpoint {endpoint:?}"))?
            .display();
        let mut inner = self.lock();
        if !inner.state.clients.iter().any(|c| c == &endpoint) {
            inner.state.clients.push(endpoint);
            drop(inner);
            self.save()?;
            self.bump();
        }
        Ok(())
    }

    pub fn remove_client(&self, endpoint: &str) -> Result<()> {
        let mut inner = self.lock();
        let before = inner.state.clients.len();
        inner.state.clients.retain(|c| c != endpoint);
        let changed = before != inner.state.clients.len();
        drop(inner);
        if changed {
            self.save()?;
            self.bump();
        }
        Ok(())
    }

    pub fn enabled_ports(&self) -> Vec<String> {
        self.lock().state.enabled_ports.iter().cloned().collect()
    }

    pub fn is_enabled(&self, busid: &str) -> bool {
        self.lock().state.enabled_ports.contains(busid)
    }

    fn save(&self) -> Result<()> {
        // Keep the state lock across the atomic write so concurrent saves
        // cannot reorder an older snapshot over a newer one.
        let inner = self.lock();
        save(&self.state_path, &inner.state)
    }

    /// Arm everything that was enabled in the previous run.
    pub fn start(&self) {
        let enabled = self.enabled_ports();
        let enabled_set: BTreeSet<String> = enabled.iter().cloned().collect();
        let released = self
            .usbguard
            .reconcile(&enabled_set, self.auto_authorize, true);
        self.restore_released_authorization(&released);
        for busid in enabled {
            let _guard = self.ops.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = self.enable_locked(&busid) {
                tracing::error!(%busid, error = %err, "cannot arm USB port");
                self.set_error(&busid, format!("{err:#}"));
            }
        }
        self.bump();
    }

    pub fn set_enabled(&self, busid: &str, enabled: bool) -> Result<()> {
        if !is_safe_busid(busid) {
            bail!("invalid busid {busid:?}");
        }
        if self.stopping.load(Ordering::Relaxed) {
            bail!("the node is shutting down");
        }
        let _guard = self.ops.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopping.load(Ordering::Relaxed) {
            bail!("the node is shutting down");
        }
        if enabled {
            self.clear_usbguard_block(busid);
            if let Err(err) = self.enable_locked(busid) {
                self.usbguard.release_port(busid);
                if self.auto_authorize {
                    self.restore_released_authorization(&[busid.to_string()]);
                }
                return Err(err);
            }
            let mut inner = self.lock();
            inner.state.enabled_ports.insert(busid.to_string());
            inner.errors.remove(busid);
            drop(inner);
            self.save()?;
            tracing::info!(busid, "USB port enabled");
        } else {
            // Drop it from the selected set *before* restoring the driver so
            // the monitor thread cannot re-arm and re-bind it in the window
            // between the two operations.
            {
                let mut inner = self.lock();
                inner.state.enabled_ports.remove(busid);
                inner.errors.remove(busid);
                inner.last_bind.remove(busid);
            }
            self.save()?;
            self.disable_locked(busid)?;
            self.clear_usbguard_block(busid);
            tracing::info!(busid, "USB port disabled");
        }
        self.bump();
        Ok(())
    }

    fn ensure_host(&self) -> Result<()> {
        if self.sysfs.usbip_host_dir().is_dir() {
            return Ok(());
        }
        if !system::ensure_module("usbip-host", self.modprobe)? {
            bail!(
                "kernel driver usbip-host is not available; install/load the kernel usbip \
                 modules and run `modprobe usbip-host` (the usbip CLI package is not needed)"
            );
        }
        if !self.sysfs.usbip_host_dir().is_dir() {
            bail!("usbip-host driver did not appear under /sys/bus/usb/drivers");
        }
        Ok(())
    }

    fn enable_locked(&self, busid: &str) -> Result<()> {
        if !is_safe_busid(busid) {
            bail!("invalid busid {busid:?}");
        }
        self.ensure_host()?;
        // Check the device before touching match_busid. Arming a hub or a
        // virtual vhci device would leave a permanent entry that can never be
        // safely removed while the port is empty.
        let dev = self.sysfs.find(busid)?;
        if let Some(dev) = &dev {
            if dev.is_virtual() {
                bail!("refusing to export a device on the virtual vhci controller");
            }
            if dev.device.b_device_class == 0x09 {
                bail!("hubs are not exported; select a downstream port instead");
            }
        }
        if self.auto_authorize {
            self.usbguard.protect_port(busid);
        }
        export::arm(&self.sysfs, busid)?;
        if let Some(dev) = dev {
            if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) {
                export::bind(&self.sysfs, busid, self.modprobe, self.auto_authorize)
                    .with_context(|| format!("cannot claim {busid} for usbip-host"))?;
            }
        }
        Ok(())
    }

    fn disable_locked(&self, busid: &str) -> Result<()> {
        if !is_safe_busid(busid) {
            bail!("invalid busid {busid:?}");
        }
        let mut release_result = Ok(());
        match self.sysfs.find(busid) {
            Ok(Some(dev)) => {
                if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
                    if let Err(err) = export::unbind(&self.sysfs, busid, None) {
                        release_result = Err(err)
                            .with_context(|| format!("cannot release {busid} from usbip-host"));
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                release_result =
                    Err(err).with_context(|| format!("cannot inspect USB device {busid}"));
            }
        }
        if self.sysfs.usbip_host_dir().is_dir() && export::is_armed(&self.sysfs, busid) {
            let _ = export::disarm(&self.sysfs, busid);
        }
        self.usbguard.release_port(busid);
        if self.auto_authorize {
            self.restore_released_authorization(&[busid.to_string()]);
        }
        release_result
    }

    fn restore_released_authorization(&self, busids: &[String]) {
        for busid in busids {
            if let Err(err) = export::restore_local_authorization(&self.sysfs, busid) {
                tracing::debug!(
                    %busid,
                    error = %err,
                    "cannot restore local device authorization"
                );
            }
        }
    }

    /// Reconcile the kernel with the selected port set. Called on every uevent
    /// and on a short poll fallback.
    pub fn sync(&self) {
        if self.stopping.load(Ordering::Relaxed) {
            return;
        }
        let enabled: BTreeSet<String> = self.enabled_ports().into_iter().collect();
        let stale = export::armed_busids(&self.sysfs)
            .into_iter()
            .any(|busid| !enabled.contains(&busid));
        if enabled.is_empty() && !stale {
            let _guard = self.ops.lock().unwrap_or_else(|e| e.into_inner());
            if self.stopping.load(Ordering::Relaxed) {
                return;
            }
            let enabled: BTreeSet<String> = self.enabled_ports().into_iter().collect();
            let released = self
                .usbguard
                .reconcile(&enabled, self.auto_authorize, false);
            self.restore_released_authorization(&released);
            return;
        }
        if !enabled.is_empty() && self.ensure_host().is_err() {
            for busid in &enabled {
                self.set_error(busid, "usbip-host is not available".into());
            }
            return;
        }

        // Serialize with enable/disable so a restore cannot be undone by a
        // concurrent reconcile pass.
        let _guard = self.ops.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopping.load(Ordering::Relaxed) {
            return;
        }
        // The selection may have changed while we waited for the lock.
        let enabled: BTreeSet<String> = self.enabled_ports().into_iter().collect();
        let released = self
            .usbguard
            .reconcile(&enabled, self.auto_authorize, false);
        self.restore_released_authorization(&released);
        // Capture stale entries now, but release them only after the enabled
        // ports are reconciled. A slow unbind on a disabled port must not delay
        // a device that just appeared on an active port.
        let stale: Vec<String> = export::armed_busids(&self.sysfs)
            .into_iter()
            .filter(|busid| !enabled.contains(busid))
            .collect();

        for busid in enabled {
            if !export::is_armed(&self.sysfs, &busid) {
                if let Err(err) = export::arm(&self.sysfs, &busid) {
                    self.set_error(&busid, format!("{err:#}"));
                    continue;
                }
                tracing::info!(%busid, "re-armed USB port");
                self.bump();
            }

            let dev = match self.sysfs.find(&busid) {
                Ok(dev) => dev,
                Err(err) => {
                    self.set_error(&busid, format!("{err:#}"));
                    continue;
                }
            };
            let Some(dev) = dev else {
                self.clear_error(&busid);
                self.reset_claim_failures(&busid);
                continue;
            };
            if dev.is_virtual() {
                self.set_error(&busid, "virtual vhci device ignored".into());
                continue;
            }
            if dev.device.b_device_class == 0x09 {
                self.set_error(&busid, "hub (select a downstream port)".into());
                continue;
            }
            if self.is_usbguard_blocked(&busid) {
                if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
                    match export::unbind(&self.sysfs, &busid, None) {
                        Ok(driver) => {
                            tracing::info!(
                                %busid,
                                driver = ?driver,
                                "released device from usbip-host because USBGuard blocked it"
                            );
                            self.bump();
                        }
                        Err(err) => {
                            tracing::warn!(
                                %busid,
                                error = %err,
                                "cannot release manually blocked device from usbip-host"
                            );
                        }
                    }
                }
                self.clear_error(&busid);
                self.reset_claim_failures(&busid);
                continue;
            }
            if dev.driver.as_deref() == Some(USBIP_HOST_DRIVER) {
                if self.auto_authorize && dev.authorized == Some(false) {
                    let should_try = self
                        .lock()
                        .last_bind
                        .get(&busid)
                        .map(|at| at.elapsed() >= BIND_RETRY)
                        .unwrap_or(true);
                    if should_try {
                        self.lock().last_bind.insert(busid.clone(), Instant::now());
                        match export::ensure_authorized(&self.sysfs, &busid) {
                            Ok(()) => {
                                self.reset_claim_failures(&busid);
                                self.clear_error(&busid);
                                self.bump();
                            }
                            Err(err) => {
                                self.set_error(
                                    &busid,
                                    format!("cannot authorize exported device: {err:#}"),
                                );
                            }
                        }
                    }
                    continue;
                }
                self.clear_error(&busid);
                self.reset_claim_failures(&busid);
                continue;
            }
            if dev.is_in_use() {
                continue;
            }

            let (should_try, failures) = {
                let inner = self.lock();
                let failures = inner.claim_failures.get(&busid).copied().unwrap_or(0);
                let delay = claim_retry_delay(failures);
                let due = inner
                    .last_bind
                    .get(&busid)
                    .map(|at| at.elapsed() >= delay)
                    .unwrap_or(true);
                (due, failures)
            };
            if !should_try {
                continue;
            }
            self.lock().last_bind.insert(busid.clone(), Instant::now());

            match export::bind(&self.sysfs, &busid, self.modprobe, self.auto_authorize) {
                Ok(info) => {
                    tracing::info!(
                        %busid,
                        previous_driver = ?info.original_driver,
                        "claimed newly appeared USB device"
                    );
                    self.reset_claim_failures(&busid);
                    self.clear_error(&busid);
                    self.bump();
                }
                Err(err) => {
                    tracing::debug!(
                        %busid,
                        attempt = failures + 1,
                        error = %err,
                        "claim attempt failed"
                    );
                    self.lock()
                        .claim_failures
                        .insert(busid.clone(), failures.saturating_add(1));
                    self.set_error(&busid, format!("{err:#}"));
                }
            }
        }

        for busid in stale {
            self.release_stale(&busid);
        }
    }

    /// Release a device that appeared on a port no longer in the selection.
    ///
    /// Only call this while the device is bound to `usbip-host`: the unbind
    /// path only deletes a match entry after the driver is detached. An empty
    /// port keeps its kernel entry (there is no safe userspace way to clear an
    /// `ADDED` entry), but nothing is claimed until a device shows up.
    fn release_stale(&self, busid: &str) {
        let dev = match self.sysfs.find(busid) {
            Ok(Some(dev)) => dev,
            _ => return,
        };
        if dev.driver.as_deref() != Some(USBIP_HOST_DRIVER) {
            return;
        }
        let should_try = self
            .lock()
            .last_bind
            .get(busid)
            .map(|at| at.elapsed() >= BIND_RETRY)
            .unwrap_or(true);
        if !should_try {
            return;
        }
        self.lock()
            .last_bind
            .insert(busid.to_string(), Instant::now());
        tracing::info!(%busid, "releasing device found on a disabled port");
        match export::unbind(&self.sysfs, busid, None) {
            Ok(driver) => {
                tracing::info!(%busid, driver = ?driver, "restored local driver on disabled port");
                self.bump();
            }
            Err(err) => {
                tracing::warn!(%busid, error = %err, "cannot release device on a disabled port");
            }
        }
    }

    fn reset_claim_failures(&self, busid: &str) {
        let mut inner = self.lock();
        inner.claim_failures.remove(busid);
        inner.last_bind.remove(busid);
    }

    fn set_error(&self, busid: &str, error: String) {
        let mut inner = self.lock();
        if inner.errors.get(busid) != Some(&error) {
            inner.errors.insert(busid.to_string(), error);
            drop(inner);
            self.bump();
        }
    }

    fn clear_error(&self, busid: &str) {
        let mut inner = self.lock();
        if inner.errors.remove(busid).is_some() {
            drop(inner);
            self.bump();
        }
    }

    /// State published to clients: selected ports only.
    pub fn client_snapshot(&self) -> Vec<PortState> {
        let enabled: BTreeSet<String> = self.lock().state.enabled_ports.clone();
        let errors = self.lock().errors.clone();
        let mut out = Vec::new();
        for busid in &enabled {
            let dev = self.sysfs.find(busid).ok().flatten();
            out.push(port_state(busid, true, dev.as_ref(), errors.get(busid)));
        }
        // `updated_at` is a UI timestamp, not part of the control state. Keep
        // it stable here so the node only publishes a new version when the
        // device really changes, not on every 200 ms monitor tick.
        for port in &mut out {
            port.updated_at = 0;
        }
        sort_ports(&mut out);
        out
    }

    /// State for the node dashboard: current devices, empty physical ports and
    /// every enabled port.
    pub fn ui_snapshot(&self) -> Vec<PortState> {
        let enabled: BTreeSet<String> = self.lock().state.enabled_ports.clone();
        let errors = self.lock().errors.clone();
        let mut map: BTreeMap<String, PortState> = BTreeMap::new();

        if let Ok(devices) = self.sysfs.devices() {
            for dev in devices {
                if dev.is_virtual() {
                    continue;
                }
                let busid = dev.device.busid.clone();
                let is_enabled = enabled.contains(&busid);
                map.insert(
                    busid.clone(),
                    port_state(&busid, is_enabled, Some(&dev), errors.get(&busid)),
                );
            }
        }
        if let Ok(ports) = self.sysfs.physical_ports() {
            for port in ports {
                map.entry(port.busid.clone()).or_insert_with(|| {
                    let mut state =
                        PortState::empty(port.busid.clone(), enabled.contains(&port.busid));
                    state.updated_at = now_millis();
                    state
                });
            }
        }
        for busid in &enabled {
            map.entry(busid.clone()).or_insert_with(|| {
                let mut state = PortState::empty(busid.clone(), true);
                state.error = errors.get(busid).cloned();
                state.updated_at = now_millis();
                state
            });
        }

        let mut out: Vec<PortState> = map.into_values().collect();
        sort_ports(&mut out);
        out
    }

    /// Called on graceful shutdown: restore local drivers, but keep the
    /// selected ports persisted for the next start.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _guard = self.ops.lock().unwrap_or_else(|e| e.into_inner());
        let enabled = self.enabled_ports();
        for busid in enabled {
            if let Err(err) = self.disable_locked(&busid) {
                tracing::warn!(%busid, error = %err, "cannot restore driver at shutdown");
            }
        }
    }

    pub fn describe(&self, busid: &str) -> String {
        let enabled = self.is_enabled(busid);
        match self.sysfs.find(busid) {
            Ok(Some(dev)) => format!(
                "{} ({}) driver={:?} enabled={}",
                dev.vid_pid(),
                dev.device.speed_name(),
                dev.driver,
                enabled
            ),
            Ok(None) => format!("empty enabled={enabled}"),
            Err(err) => format!("error: {err:#}"),
        }
    }
}

fn port_state(
    busid: &str,
    enabled: bool,
    dev: Option<&LocalDevice>,
    error: Option<&String>,
) -> PortState {
    match dev {
        Some(dev) => PortState {
            busid: busid.to_string(),
            enabled,
            present: true,
            exported: dev.is_exported(),
            in_use: dev.is_in_use(),
            is_hub: dev.device.b_device_class == 0x09,
            device: Some(device_snapshot(dev)),
            error: error.cloned(),
            updated_at: now_millis(),
        },
        None => {
            let mut state = PortState::empty(busid, enabled);
            state.error = error.cloned();
            state
        }
    }
}

pub fn device_snapshot(dev: &LocalDevice) -> DeviceSnapshot {
    DeviceSnapshot {
        busid: dev.device.busid.clone(),
        vid: dev.device.id_vendor,
        pid: dev.device.id_product,
        vid_pid: dev.vid_pid(),
        product: dev.product.clone(),
        manufacturer: dev.manufacturer.clone(),
        serial: dev.serial.clone(),
        speed: dev.device.speed_name().to_string(),
        busnum: dev.device.busnum,
        devnum: dev.device.devnum,
        interfaces: dev.interfaces.len(),
        is_hub: dev.device.b_device_class == 0x09,
    }
}

fn sort_ports(ports: &mut [PortState]) {
    ports.sort_by(|a, b| natural_cmp(&a.busid, &b.busid));
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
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

    #[test]
    fn claim_retry_starts_fast_then_backs_off() {
        assert!(claim_retry_delay(0).is_zero());
        assert!(claim_retry_delay(1) < BIND_RETRY);
        assert!(claim_retry_delay(3) < BIND_RETRY);
        assert_eq!(claim_retry_delay(6), BIND_RETRY);
    }

    #[test]
    fn config_peers_apply_without_losing_runtime_additions() {
        let root = tempfile::tempdir().unwrap();
        let state_path = root.path().join("local.json");
        let manager =
            PortManager::new(Sysfs::with_root(root.path()), state_path, false, true).unwrap();
        manager
            .apply_config_clients(vec!["10.0.0.1:3241".into()])
            .unwrap();
        manager.add_client("10.0.0.2:3241").unwrap();
        assert_eq!(manager.clients(), ["10.0.0.1:3241", "10.0.0.2:3241"]);

        manager
            .apply_config_clients(vec!["10.0.0.3:3241".into()])
            .unwrap();
        assert_eq!(manager.clients(), ["10.0.0.3:3241", "10.0.0.2:3241"]);
    }

    #[test]
    fn empty_port_can_be_armed_and_disarmed() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("bus/usb/drivers/usbip-host");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("match_busid"), "").unwrap();
        let state_path = root.path().join("state.json");
        let manager =
            PortManager::new(Sysfs::with_root(root.path()), state_path, false, true).unwrap();

        manager.set_enabled("1-4", true).unwrap();
        assert!(manager.is_enabled("1-4"));
        assert!(export::is_armed(&manager.sysfs, "1-4"));
        assert_eq!(manager.client_snapshot()[0].busid, "1-4");
        assert!(!manager.client_snapshot()[0].present);
        assert_eq!(manager.client_snapshot()[0].updated_at, 0);

        manager.set_enabled("1-4", false).unwrap();
        assert!(!manager.is_enabled("1-4"));
        // A real sysfs attribute removes the entry on `del`; the fake file
        // just records the command.
        let match_busid = fs::read_to_string(host.join("match_busid")).unwrap();
        assert_eq!(match_busid, "del 1-4");
    }

    #[test]
    fn enabling_and_disabling_port_updates_usbguard_guard() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("bus/usb/drivers/usbip-host");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("match_busid"), "").unwrap();
        let fake = crate::usbguard::tests::fake_usbguard(root.path());
        fs::write(root.path().join("rules.state"), "").unwrap();
        let manager = PortManager::with_usbguard(
            Sysfs::with_root(root.path()),
            root.path().join("state.json"),
            false,
            true,
            UsbGuard::with_program(fake),
        )
        .unwrap();

        manager.set_enabled("1-4", true).unwrap();
        let rules = fs::read_to_string(root.path().join("rules.state")).unwrap();
        assert!(rules.contains("block via-port \"1-4\" label \"usbflow\""));

        manager.set_enabled("1-4", false).unwrap();
        let rules = fs::read_to_string(root.path().join("rules.state")).unwrap();
        assert!(
            rules.trim().is_empty(),
            "disabled port guard must be removed: {rules}"
        );
        let allow = fs::read_to_string(root.path().join("allow.log")).unwrap();
        assert!(allow.contains("via-port \"1-4\""));
    }
}
