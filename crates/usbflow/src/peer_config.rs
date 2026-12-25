//! Symmetric peer configuration (`/etc/usbflow/peer.toml`).
//!
//! A peer combines both directions in one daemon: it exposes local USB ports,
//! accepts control links from other peers, and attaches ports offered by the
//! peers listed in `peers`. Every runtime and auth setting for both
//! directions lives here; the TUI edits this file directly.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::client::Endpoint;
use crate::client_config::ClientConfig;
use crate::config::{parse_toml, validate_token_chars, AuthConfig, DEFAULT_MIN_TOKEN_LEN};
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

    /// USB/IP listener used by peers for the data plane.
    #[serde(default = "default_usbip_listen")]
    pub usbip_listen: String,

    /// Address peers should connect to for USB/IP. Empty means "use the source
    /// IP of the control connection".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<String>,

    /// Control listener that accepts incoming control links from other peers.
    #[serde(default = "default_control_listen")]
    pub control_listen: String,

    /// Control endpoints of peers this host should publish its ports to.
    #[serde(default)]
    pub peers: Vec<String>,

    /// Dashboard and TUI endpoint. Keep it on localhost or a VPN address.
    #[serde(default = "default_web")]
    pub web_listen: String,

    /// Directory holding `local.json` (ports/peer links) and `remote.json`
    /// (approvals, per-port toggles and owned vhci attachments).
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,

    /// Accept any peer that presents the shared token. Approval can still be
    /// revoked in the dashboard/TUI.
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

    /// Authorize a device after `usbip-host` binds it. Keep this on when
    /// USBGuard holds ADB-capable phones unauthorized; turn it off to leave
    /// kernel authorization untouched.
    #[serde(default = "default_true")]
    pub auto_authorize: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,

    /// Shared secret for control and USB/IP on every peer link.
    #[serde(default)]
    pub auth: AuthConfig,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            peer_id: None,
            name: None,
            usbip_listen: default_usbip_listen(),
            advertise: None,
            control_listen: default_control_listen(),
            peers: Vec::new(),
            web_listen: default_web(),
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
            auth: AuthConfig {
                required: true,
                token: None,
                token_file: Some(PathBuf::from("/etc/usbflow/token")),
                min_token_len: DEFAULT_MIN_TOKEN_LEN,
            },
        }
    }
}

impl PeerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let cfg = Self::load_unchecked(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse a config file without resolving the token or checking runtime
    /// readiness. Used by the TUI editor so a half-configured file can be
    /// opened, completed and saved.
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
        self.validate_structure()?;
        self.token()?;
        Ok(())
    }

    /// Validate fields that can be checked without reading the token file.
    /// The TUI uses this before saving so setup can be completed even before
    /// `/etc/usbflow/token` is created.
    pub fn validate_structure(&self) -> Result<()> {
        let usbip: std::net::SocketAddr = self
            .usbip_listen
            .parse()
            .with_context(|| format!("invalid usbip_listen {:?}", self.usbip_listen))?;
        let control: std::net::SocketAddr = self
            .control_listen
            .parse()
            .with_context(|| format!("invalid control_listen {:?}", self.control_listen))?;
        let web: std::net::SocketAddr = self
            .web_listen
            .parse()
            .with_context(|| format!("invalid web_listen {:?}", self.web_listen))?;
        if usbip == control || usbip == web || control == web {
            bail!("usbip_listen, control_listen and web_listen must use different addresses");
        }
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
        if self.auth.token.is_some() && self.auth.token_file.is_some() {
            bail!("set only one of `auth.token` and `auth.token_file`");
        }
        if self.auth.min_token_len < DEFAULT_MIN_TOKEN_LEN {
            bail!("auth.min_token_len must be at least {DEFAULT_MIN_TOKEN_LEN}");
        }
        if let Some(token) = &self.auth.token {
            let token = token.trim();
            if token.is_empty() {
                bail!("`auth.token` is empty");
            }
            validate_token_chars(token)?;
            let min = DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len);
            if token.len() < min {
                bail!(
                    "auth token is too short ({} < {} bytes); use `openssl rand -hex 32`",
                    token.len(),
                    min
                );
            }
        }
        if self.auth.required && self.auth.token.is_none() && self.auth.token_file.is_none() {
            bail!("`auth.required = true` but no token/token_file is configured");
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

    pub fn token(&self) -> Result<String> {
        let token = self
            .auth
            .resolved_token()?
            .context("peer config needs [auth] token or token_file")?;
        if token.len() < DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len) {
            bail!(
                "auth token is too short ({} < {} bytes); use `openssl rand -hex 32`",
                token.len(),
                DEFAULT_MIN_TOKEN_LEN.max(self.auth.min_token_len)
            );
        }
        Ok(token)
    }

    /// Build the sending-side daemon config (USB/IP export + outbound control
    /// links). `web_listen` is unused because the peer serves one combined UI.
    pub fn node_config(&self) -> NodeConfig {
        NodeConfig {
            node_id: Some(self.peer_id()),
            name: Some(self.name()),
            usbip_listen: self.usbip_listen.clone(),
            advertise: self.advertise.clone(),
            clients: self.peers.clone(),
            web_listen: "127.0.0.1:0".into(),
            state_file: self.state_dir.join("local.json"),
            modprobe: self.modprobe,
            auto_authorize: self.auto_authorize,
            handshake_timeout_secs: self.handshake_timeout_secs,
            max_sessions: self.max_sessions,
            session_poll_secs: self.session_poll_secs,
            log_level: self.log_level.clone(),
            auth: self.auth.clone(),
        }
    }

    /// Build the receiving-side daemon config (inbound control + vhci attach).
    /// `web_listen` is unused because the peer serves one combined UI.
    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            listen: self.control_listen.clone(),
            web_listen: "127.0.0.1:0".into(),
            auto_approve: self.auto_approve,
            auto_attach: self.auto_attach,
            offline_grace_secs: self.offline_grace_secs,
            retry_ms: self.retry_ms,
            handshake_timeout_secs: self.handshake_timeout_secs,
            state_file: self.state_dir.join("remote.json"),
            modprobe: self.modprobe,
            log_level: self.log_level.clone(),
            self_id: Some(self.peer_id()),
            auth: self.auth.clone(),
        }
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_usbip_listen() -> String {
    "0.0.0.0:3240".into()
}
fn default_control_listen() -> String {
    "0.0.0.0:3241".into()
}
fn default_web() -> String {
    "127.0.0.1:8080".into()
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
        let token_file = dir.join("token");
        fs::write(&token_file, "0123456789abcdef0123456789abcdef\n").unwrap();
        toml::from_str(&format!(
            r#"
peer_id = "mesin-a"
name = "Mesin A"
usbip_listen = "127.0.0.1:13240"
control_listen = "127.0.0.1:13241"
web_listen = "127.0.0.1:18080"
peers = ["127.0.0.1:23241", "127.0.0.1:33241"]
state_dir = "{}"
auto_approve = false
advertise = "10.8.0.1"
[auth]
required = true
token_file = "{}"
"#,
            dir.display(),
            token_file.display()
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

        let node = cfg.node_config();
        assert_eq!(node.node_id(), "mesin-a");
        assert_eq!(node.name(), "Mesin A");
        assert_eq!(node.usbip_listen, "127.0.0.1:13240");
        assert_eq!(node.clients, ["127.0.0.1:23241", "127.0.0.1:33241"]);
        assert_eq!(node.state_file, dir.path().join("local.json"));
        assert!(node.auto_authorize);

        let client = cfg.client_config();
        assert_eq!(client.listen, "127.0.0.1:13241");
        assert!(!client.auto_approve);
        assert_eq!(client.state_file, dir.path().join("remote.json"));
        assert_eq!(client.self_id.as_deref(), Some("mesin-a"));
        assert_eq!(client.token().unwrap(), cfg.token().unwrap());
    }

    #[test]
    fn saves_and_reloads_config_without_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("peer.toml");
        let token_file = dir.path().join("token-not-created-yet");
        let cfg = PeerConfig {
            peer_id: Some("mesin-b".into()),
            name: Some("Mesin B".into()),
            usbip_listen: "10.8.0.2:3240".into(),
            control_listen: "10.8.0.2:3241".into(),
            web_listen: "127.0.0.1:8080".into(),
            peers: vec!["10.8.0.1:3241".into()],
            state_dir: dir.path().join("state"),
            auto_approve: false,
            auto_authorize: false,
            offline_grace_secs: 7,
            auth: AuthConfig {
                required: true,
                token_file: Some(token_file.clone()),
                ..AuthConfig::default()
            },
            ..PeerConfig::default()
        };

        // Saving must work before the token file exists.
        cfg.validate_structure().unwrap();
        assert!(cfg.validate().is_err());
        cfg.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("peer_id = \"mesin-b\""));
        assert!(text.contains("token_file"));
        let mut loaded = PeerConfig::load_unchecked(&path).unwrap();
        assert_eq!(loaded.peer_id(), "mesin-b");
        assert_eq!(loaded.peers, ["10.8.0.1:3241"]);
        assert!(!loaded.auto_approve);
        assert!(!loaded.auto_authorize);
        assert_eq!(loaded.offline_grace_secs, 7);
        assert_eq!(
            loaded.auth.token_file.as_deref(),
            Some(token_file.as_path())
        );
        loaded.auth.token_file = None;
        loaded.auth.token = Some("0123456789abcdef0123456789abcdef".into());
        loaded.save(&path).unwrap();
        let loaded = PeerConfig::load(&path).unwrap();
        assert_eq!(loaded.token().unwrap(), "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn rejects_whitespace_token_and_sanitizes_toml_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.toml");
        let mut cfg = PeerConfig::default();
        cfg.auth.token = Some("0123456789abcdef with space".into());
        assert!(cfg.validate_structure().is_err());

        fs::write(
            &path,
            "peer_id = \"a\"\nauth = { token = \"0123456789abcdef0123456789abcdef\" } broken\n",
        )
        .unwrap();
        let err = PeerConfig::load_unchecked(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("0123456789abcdef0123456789abcdef"));
        assert!(text.contains("invalid TOML"));
    }

    #[test]
    fn rejects_conflicting_listeners_and_bad_peers() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.web_listen = cfg.control_listen.clone();
        assert!(cfg.validate().is_err());

        let mut cfg = config(dir.path());
        cfg.peers.push("not a host".into());
        assert!(cfg.validate().is_err());
    }
}
