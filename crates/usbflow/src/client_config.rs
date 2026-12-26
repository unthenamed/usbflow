//! Internal receiving-side configuration derived from `PeerConfig`.
//!
//! A *client* accepts control connections from peers, shows them in its
//! dashboard and attaches the selected peer ports to the local `vhci-hcd`.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::parse_toml;

pub const DEFAULT_CLIENT_CONFIG: &str = "/etc/usbflow/client.toml";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    /// Accept any peer that connects. Approval can still be revoked in the
    /// dashboard.
    #[serde(default = "default_true")]
    pub auto_approve: bool,

    /// Attach enabled ports automatically.
    #[serde(default = "default_true")]
    pub auto_attach: bool,

    /// Keep a disconnected peer in the UI for this long before detaching its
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
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            auto_approve: true,
            auto_attach: true,
            offline_grace_secs: default_grace(),
            retry_ms: default_retry_ms(),
            handshake_timeout_secs: default_timeout(),
            state_file: default_state(),
            modprobe: true,
            log_level: None,
            self_id: None,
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
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.retry_ms == 0 {
            bail!("`retry_ms` must be greater than zero");
        }
        Ok(())
    }

    pub fn retry(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.retry_ms)
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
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
