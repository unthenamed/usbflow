//! Internal sending-side configuration derived from `PeerConfig`.
//!
//! A *node* owns physical USB ports. It keeps the selected busids armed in the
//! kernel stub driver, publishes their state to one or more clients and serves
//! USB/IP on `usbip_listen`.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::client::Endpoint;
use crate::config::{parse_toml, AuthConfig, Config, DEFAULT_MIN_TOKEN_LEN};
use crate::system;

pub const DEFAULT_NODE_CONFIG: &str = "/etc/usbflow/node.toml";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Stable identity shown on clients. Defaults to the hostname.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Human readable name. Defaults to `node_id`.
    #[serde(default)]
    pub name: Option<String>,

    /// USB/IP listener. Clients connect here for the data plane.
    #[serde(default = "default_usbip_listen")]
    pub usbip_listen: String,

    /// Address clients should connect to. Empty means "use the source IP of
    /// the control connection", which is usually the WireGuard address.
    #[serde(default)]
    pub advertise: Option<String>,

    /// Control endpoints of clients this node should register with.
    #[serde(default)]
    pub clients: Vec<String>,

    /// Local management UI. Keep it on localhost and use an SSH tunnel if the
    /// laptop is remote.
    #[serde(default = "default_node_web")]
    pub web_listen: String,

    /// Where the selected ports and client list are persisted.
    #[serde(default = "default_node_state")]
    pub state_file: PathBuf,

    #[serde(default = "default_true")]
    pub modprobe: bool,

    /// Authorize devices after `usbip-host` binds them (USBGuard/ADB handoff).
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

    /// Shared secret for control and USB/IP. A node always requires one.
    #[serde(default)]
    pub auth: AuthConfig,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            node_id: None,
            name: None,
            usbip_listen: default_usbip_listen(),
            advertise: None,
            clients: Vec::new(),
            web_listen: default_node_web(),
            state_file: default_node_state(),
            modprobe: true,
            auto_authorize: true,
            handshake_timeout_secs: default_timeout(),
            max_sessions: default_max_sessions(),
            session_poll_secs: default_poll(),
            log_level: None,
            auth: AuthConfig::default(),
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
        self.usbip_listen
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid usbip_listen {:?}", self.usbip_listen))?;
        self.web_listen
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid web_listen {:?}", self.web_listen))?;
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.session_poll_secs == 0 {
            bail!("`session_poll_secs` must be greater than zero");
        }
        if self.max_sessions == 0 {
            bail!("`max_sessions` must be greater than zero");
        }
        if self.auth.min_token_len < DEFAULT_MIN_TOKEN_LEN {
            bail!("auth.min_token_len must be at least {DEFAULT_MIN_TOKEN_LEN}");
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
        self.token()?;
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

    pub fn token(&self) -> Result<String> {
        let token = self
            .auth
            .resolved_token()?
            .context("node config needs [auth] token or token_file")?;
        if token.len() < DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len) {
            bail!(
                "auth token is too short ({} < {} bytes); use `openssl rand -hex 32`",
                token.len(),
                DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len)
            );
        }
        Ok(token)
    }

    /// Static USB/IP config. The dynamic port filter is supplied separately.
    pub fn usbip_config(&self, token: &str) -> Config {
        let mut cfg = Config {
            listen: self.usbip_listen.clone(),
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
            auth: AuthConfig {
                required: true,
                token: Some(token.to_string()),
                token_file: None,
                min_token_len: DEFAULT_MIN_TOKEN_LEN,
            },
        };
        cfg.auth.required = true;
        cfg
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_usbip_listen() -> String {
    "0.0.0.0:3240".into()
}
fn default_node_web() -> String {
    "127.0.0.1:8080".into()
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
