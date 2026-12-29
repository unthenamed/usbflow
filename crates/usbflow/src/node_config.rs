//! Internal sending-side configuration derived from `PeerConfig`.
//!
//! A *node* owns physical USB ports. It keeps the selected busids armed in the
//! kernel stub driver, publishes their state to one or more peers and serves
//! USB/IP on the shared peer listener.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::client::Endpoint;
use crate::config::{parse_toml, Config, DEFAULT_PORT};
use crate::system;

pub const DEFAULT_NODE_CONFIG: &str = "/etc/usbflow/node.toml";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Stable identity shown on peers. Defaults to the hostname.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Human readable name. Defaults to `node_id`.
    #[serde(default)]
    pub name: Option<String>,

    /// Shared peer listener used for USB/IP, control and dashboard.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Address peers should connect to. Empty means "use the source IP of
    /// the control connection", which is usually the WireGuard address.
    #[serde(default)]
    pub advertise: Option<String>,

    /// Peer endpoints this node should register with.
    #[serde(default)]
    pub clients: Vec<String>,

    /// Where the selected ports and peer list are persisted.
    #[serde(default = "default_node_state")]
    pub state_file: PathBuf,

    #[serde(default = "default_true")]
    pub modprobe: bool,

    /// Dynamically guard enabled ports in USBGuard and authorize devices after
    /// `usbip-host` binds them (ADB/MTP handoff). Falls back to sysfs if the
    /// USBGuard CLI/daemon is unavailable.
    #[serde(default = "default_true")]
    pub auto_authorize: bool,

    #[serde(default = "default_timeout")]
    pub handshake_timeout_secs: u64,

    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,

    #[serde(default = "default_poll")]
    pub session_poll_secs: u64,

    #[serde(default)]
    pub log_level: Option<String>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            node_id: None,
            name: None,
            listen: default_listen(),
            advertise: None,
            clients: Vec::new(),
            state_file: default_node_state(),
            modprobe: true,
            auto_authorize: true,
            handshake_timeout_secs: default_timeout(),
            max_sessions: default_max_sessions(),
            session_poll_secs: default_poll(),
            log_level: None,
        }
    }
}

impl NodeConfig {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let cfg: Self = parse_toml(&raw, path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        self.listen
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid listen {:?}", self.listen))?;
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.session_poll_secs == 0 {
            bail!("`session_poll_secs` must be greater than zero");
        }
        if self.max_sessions == 0 {
            bail!("`max_sessions` must be greater than zero");
        }
        let id = self.node_id();
        if id.len() > 64
            || id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            bail!("node_id must be 1-64 chars of [A-Za-z0-9._-]");
        }
        for client in &self.clients {
            Endpoint::parse(client)
                .with_context(|| format!("invalid client endpoint {client:?}"))?;
        }
        if let Some(advertise) = &self.advertise {
            if !advertise.trim().is_empty() {
                Endpoint::parse(advertise)
                    .with_context(|| format!("invalid advertise address {advertise:?}"))?;
            }
        }
        Ok(())
    }

    pub fn node_id(&self) -> String {
        let raw = self
            .node_id
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(system::hostname);
        let cleaned: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        if cleaned.is_empty() {
            "usbflow-node".into()
        } else {
            cleaned
        }
    }

    pub fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.node_id())
    }

    /// Static USB/IP config. The dynamic port filter is supplied separately.
    pub fn usbip_config(&self) -> Config {
        Config {
            listen: self.listen.clone(),
            allow: vec!["*".into()],
            deny: Vec::new(),
            export: Vec::new(),
            // Ports are armed and bound by the node port manager. The USB/IP
            // server must never restore a local driver on client disconnect:
            // the port stays dedicated to usbflow for instant mode changes.
            auto_bind: false,
            auto_unbind: false,
            modprobe: self.modprobe,
            auto_authorize: self.auto_authorize,
            handshake_timeout_secs: self.handshake_timeout_secs,
            max_sessions: self.max_sessions,
            session_poll_secs: self.session_poll_secs,
            state_file: None,
            log_level: self.log_level.clone(),
        }
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_listen() -> String {
    format!("0.0.0.0:{DEFAULT_PORT}")
}
fn default_node_state() -> PathBuf {
    PathBuf::from("/var/lib/usbflow/node.json")
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    10
}
fn default_max_sessions() -> usize {
    32
}
fn default_poll() -> u64 {
    2
}
