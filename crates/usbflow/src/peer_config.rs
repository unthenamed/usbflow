//! Symmetric peer configuration (`/etc/usbflow/peer.toml`).
//!
//! A peer combines both directions in one daemon: it exposes local USB ports,
//! accepts control links from other peers, and attaches ports offered by the
//! peers listed in `peers`. USB/IP, control JSON and the dashboard all share
//! one listener. The TUI edits this file directly.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::client::Endpoint;
use crate::client_config::ClientConfig;
use crate::config::{parse_toml, DEFAULT_PORT};
use crate::node_config::NodeConfig;
use crate::system;

pub const DEFAULT_PEER_CONFIG: &str = "/etc/usbflow/peer.toml";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// Stable identity shown on other peers. Defaults to the hostname.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    /// Human readable name. Defaults to `peer_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Shared listener for USB/IP, peer control and the dashboard/TUI.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Address peers should connect to for USB/IP and control. Empty means
    /// "use the source IP of the control connection" with the local port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<String>,

    /// Shared-port endpoints of peers this host should publish its ports to.
    #[serde(default)]
    pub peers: Vec<String>,

    /// Directory holding `local.json` (ports/peer links) and `remote.json`
    /// (approvals, per-port toggles and owned vhci attachments).
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,

    /// Accept any peer that connects. Approval can still be revoked in the
    /// dashboard/TUI.
    #[serde(default = "default_true")]
    pub auto_approve: bool,

    /// Attach enabled remote ports automatically.
    #[serde(default = "default_true")]
    pub auto_attach: bool,

    /// Keep a disconnected peer's devices for this long before detaching.
    #[serde(default = "default_grace")]
    pub offline_grace_secs: u64,

    /// Delay between failed attach attempts.
    #[serde(default = "default_retry_ms")]
    pub retry_ms: u64,

    #[serde(default = "default_timeout")]
    pub handshake_timeout_secs: u64,

    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,

    #[serde(default = "default_poll")]
    pub session_poll_secs: u64,

    #[serde(default = "default_true")]
    pub modprobe: bool,

    /// Dynamically manage USBGuard authorization for exported ports: install a
    /// temporary `block via-port "<busid>"` guard while a port is enabled,
    /// authorize the device after `usbip-host` binds it, and clean the guard up
    /// when the port is disabled. This keeps ADB/MTP mode switches from
    /// resetting the gadget. Turn off to leave USBGuard and kernel
    /// authorization untouched.
    #[serde(default = "default_true")]
    pub auto_authorize: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            peer_id: None,
            name: None,
            listen: default_listen(),
            advertise: None,
            peers: Vec::new(),
            state_dir: default_state_dir(),
            auto_approve: true,
            auto_attach: true,
            offline_grace_secs: default_grace(),
            retry_ms: default_retry_ms(),
            handshake_timeout_secs: default_timeout(),
            max_sessions: default_max_sessions(),
            session_poll_secs: default_poll(),
            modprobe: true,
            auto_authorize: true,
            log_level: None,
        }
    }
}

impl PeerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let cfg = Self::load_unchecked(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse a config file without runtime validation. Used by the TUI editor
    /// so a half-configured file can be opened, completed and saved.
    pub fn load_unchecked(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        parse_toml(&raw, path)
    }

    /// Write this config atomically as TOML, creating parent directories.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate_structure()?;
        let body = toml::to_string_pretty(self).context("cannot serialize peer config")?;
        system::write_file_atomic(path, body.as_bytes(), 0o600)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_structure()
    }

    /// Validate fields that can be checked without touching runtime state.
    /// The TUI uses this before saving.
    pub fn validate_structure(&self) -> Result<()> {
        let _: SocketAddr = self
            .listen
            .parse()
            .with_context(|| format!("invalid listen {:?}", self.listen))?;
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.retry_ms == 0 {
            bail!("`retry_ms` must be greater than zero");
        }
        if self.max_sessions == 0 {
            bail!("`max_sessions` must be greater than zero");
        }
        if self.session_poll_secs == 0 {
            bail!("`session_poll_secs` must be greater than zero");
        }
        let id = self.peer_id();
        if id.len() > 64
            || id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            bail!("peer_id must be 1-64 chars of [A-Za-z0-9._-]");
        }
        for peer in &self.peers {
            Endpoint::parse(peer).with_context(|| format!("invalid peer endpoint {peer:?}"))?;
        }
        if let Some(advertise) = &self.advertise {
            if !advertise.trim().is_empty() {
                Endpoint::parse(advertise)
                    .with_context(|| format!("invalid advertise address {advertise:?}"))?;
            }
        }
        Ok(())
    }

    pub fn peer_id(&self) -> String {
        let raw = self
            .peer_id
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
            "usbflow-peer".into()
        } else {
            cleaned
        }
    }

    pub fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.peer_id())
    }

    /// Build the sending-side daemon config (USB/IP export + outbound control
    /// links).
    pub fn node_config(&self) -> NodeConfig {
        NodeConfig {
            node_id: Some(self.peer_id()),
            name: Some(self.name()),
            listen: self.listen.clone(),
            advertise: self.advertise.clone(),
            clients: self.peers.clone(),
            state_file: self.state_dir.join("local.json"),
            modprobe: self.modprobe,
            auto_authorize: self.auto_authorize,
            handshake_timeout_secs: self.handshake_timeout_secs,
            max_sessions: self.max_sessions,
            session_poll_secs: self.session_poll_secs,
            log_level: self.log_level.clone(),
        }
    }

    /// Build the receiving-side daemon config (inbound control + vhci attach).
    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            auto_approve: self.auto_approve,
            auto_attach: self.auto_attach,
            offline_grace_secs: self.offline_grace_secs,
            retry_ms: self.retry_ms,
            handshake_timeout_secs: self.handshake_timeout_secs,
            state_file: self.state_dir.join("remote.json"),
            modprobe: self.modprobe,
            log_level: self.log_level.clone(),
            self_id: Some(self.peer_id()),
        }
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_listen() -> String {
    format!("0.0.0.0:{DEFAULT_PORT}")
}
fn default_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/usbflow")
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
fn default_max_sessions() -> usize {
    32
}
fn default_poll() -> u64 {
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> PeerConfig {
        toml::from_str(&format!(
            r#"
peer_id = "mesin-a"
name = "Mesin A"
listen = "127.0.0.1:13240"
peers = ["127.0.0.1:23240", "127.0.0.1:33240"]
state_dir = "{}"
auto_approve = false
advertise = "10.8.0.1"
"#,
            dir.display()
        ))
        .unwrap()
    }

    #[test]
    fn builds_both_directions_from_one_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        cfg.validate().unwrap();
        assert_eq!(cfg.peer_id(), "mesin-a");
        assert_eq!(cfg.name(), "Mesin A");
        assert_eq!(cfg.listen, "127.0.0.1:13240");

        let node = cfg.node_config();
        assert_eq!(node.node_id(), "mesin-a");
        assert_eq!(node.name(), "Mesin A");
        assert_eq!(node.listen, "127.0.0.1:13240");
        assert_eq!(node.clients, ["127.0.0.1:23240", "127.0.0.1:33240"]);
        assert_eq!(node.state_file, dir.path().join("local.json"));
        assert!(node.auto_authorize);

        let client = cfg.client_config();
        assert!(!client.auto_approve);
        assert_eq!(client.state_file, dir.path().join("remote.json"));
        assert_eq!(client.self_id.as_deref(), Some("mesin-a"));
    }

    #[test]
    fn saves_and_reloads_config_atomically_with_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("peer.toml");
        let cfg = PeerConfig {
            peer_id: Some("mesin-b".into()),
            name: Some("Mesin B".into()),
            listen: "10.8.0.2:3240".into(),
            peers: vec!["10.8.0.1:3240".into()],
            state_dir: dir.path().join("state"),
            auto_approve: false,
            auto_authorize: false,
            offline_grace_secs: 7,
            ..PeerConfig::default()
        };

        cfg.validate_structure().unwrap();
        cfg.save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("peer_id = \"mesin-b\""));
        assert!(text.contains("listen = \"10.8.0.2:3240\""));
        assert!(!text.contains("[auth]"));
        assert!(!text.contains("token"));
        let loaded = PeerConfig::load(&path).unwrap();
        assert_eq!(loaded.peer_id(), "mesin-b");
        assert_eq!(loaded.name(), "Mesin B");
        assert_eq!(loaded.listen, "10.8.0.2:3240");
        assert_eq!(loaded.peers, ["10.8.0.1:3240"]);
        assert!(!loaded.auto_approve);
        assert!(!loaded.auto_authorize);
        assert_eq!(loaded.offline_grace_secs, 7);
        assert_eq!(loaded.state_dir, dir.path().join("state"));
    }

    #[test]
    fn sanitizes_toml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.toml");
        fs::write(
            &path,
            "listen = \"0123456789abcdef0123456789abcdef\" broken\n",
        )
        .unwrap();
        let err = PeerConfig::load_unchecked(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("0123456789abcdef0123456789abcdef"));
        assert!(text.contains("invalid TOML"));
    }

    #[test]
    fn rejects_bad_listener_peers_and_removed_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.listen = "not-an-address".into();
        assert!(cfg.validate_structure().is_err());

        let mut cfg = config(dir.path());
        cfg.peers = vec!["bad:port".into()];
        assert!(cfg.validate_structure().is_err());

        let mut cfg = config(dir.path());
        cfg.retry_ms = 0;
        assert!(cfg.validate_structure().is_err());

        let old = "listen = \"127.0.0.1:3240\"\n[auth]\nrequired = true\n";
        assert!(toml::from_str::<PeerConfig>(old).is_err());
    }
}
