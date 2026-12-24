//! Internal receiving-side configuration derived from `PeerConfig`.
//!
//! A *client* accepts control connections from nodes, shows them in its web
//! dashboard and attaches the selected node ports to the local `vhci-hcd`.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::{parse_toml, AuthConfig, DEFAULT_MIN_TOKEN_LEN};

pub const DEFAULT_CLIENT_CONFIG: &str = "/etc/usbflow/client.toml";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    /// Control listener. Put this on the WireGuard/Tailscale address.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Web dashboard. Defaults to localhost; use an SSH tunnel or bind it to
    /// the VPN address.
    #[serde(default = "default_web")]
    pub web_listen: String,

    /// Accept any node that presents the shared token. Approval can still be
    /// revoked in the dashboard.
    #[serde(default = "default_true")]
    pub auto_approve: bool,

    /// Attach enabled ports automatically.
    #[serde(default = "default_true")]
    pub auto_attach: bool,

    /// Keep a disconnected node in the UI for this long before detaching its
    /// devices. This absorbs short control-channel reconnects.
    #[serde(default = "default_grace")]
    pub offline_grace_secs: u64,

    /// Delay between failed attach attempts.
    #[serde(default = "default_retry_ms")]
    pub retry_ms: u64,

    /// Handshake timeout for control and USB/IP connections.
    #[serde(default = "default_timeout")]
    pub handshake_timeout_secs: u64,

    #[serde(default = "default_state")]
    pub state_file: PathBuf,

    #[serde(default = "default_true")]
    pub modprobe: bool,

    #[serde(default)]
    pub log_level: Option<String>,

    /// Identity of this host when embedded in a symmetric peer. A control link
    /// presenting the same id is this host dialing itself and is rejected.
    #[serde(default)]
    pub self_id: Option<String>,

    /// Shared secret used for both control and USB/IP.
    #[serde(default)]
    pub auth: AuthConfig,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            web_listen: default_web(),
            auto_approve: true,
            auto_attach: true,
            offline_grace_secs: default_grace(),
            retry_ms: default_retry_ms(),
            handshake_timeout_secs: default_timeout(),
            state_file: default_state(),
            modprobe: true,
            log_level: None,
            self_id: None,
            auth: AuthConfig::default(),
        }
    }
}

impl ClientConfig {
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
            .with_context(|| format!("invalid listen address {:?}", self.listen))?;
        self.web_listen
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid web_listen {:?}", self.web_listen))?;
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.retry_ms == 0 {
            bail!("`retry_ms` must be greater than zero");
        }
        if self.auth.min_token_len < DEFAULT_MIN_TOKEN_LEN {
            bail!("auth.min_token_len must be at least {DEFAULT_MIN_TOKEN_LEN}");
        }
        self.token()?;
        Ok(())
    }

    pub fn token(&self) -> Result<String> {
        let token = self
            .auth
            .resolved_token()?
            .context("client config needs [auth] token or token_file")?;
        if token.len() < DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len) {
            bail!(
                "auth token is too short ({} < {} bytes); use `openssl rand -hex 32`",
                token.len(),
                DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len)
            );
        }
        Ok(token)
    }

    pub fn retry(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.retry_ms)
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_listen() -> String {
    "127.0.0.1:3241".into()
}
fn default_web() -> String {
    "127.0.0.1:8081".into()
}
fn default_true() -> bool {
    true
}
fn default_grace() -> u64 {
    3
}
fn default_retry_ms() -> u64 {
    500
}
fn default_timeout() -> u64 {
    10
}
fn default_state() -> PathBuf {
    PathBuf::from("/var/lib/usbflow/client.json")
}
