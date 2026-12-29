//! Shared USB/IP server configuration and TOML parsing helpers.

use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::patterns::Acl;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/usbflow/usbflowd.toml";
pub const DEFAULT_PORT: u16 = 3240;

/// Parse TOML without echoing the offending source line into logs or API
/// errors.
pub fn parse_toml<T: serde::de::DeserializeOwned>(raw: &str, path: &Path) -> Result<T> {
    toml::from_str(raw).map_err(|err| {
        let location = err
            .span()
            .map(|span| {
                let start = span.start.min(raw.len());
                let line = raw.as_bytes()[..start]
                    .iter()
                    .filter(|byte| **byte == b'\n')
                    .count()
                    + 1;
                format!(" at line {line}")
            })
            .unwrap_or_default();
        anyhow!(
            "invalid TOML in {}{}: {}",
            path.display(),
            location,
            err.message()
        )
    })
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address the USB/IP server listens on. Keep it on WireGuard/Tailscale,
    /// or at least never expose it directly to the internet.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// ACL of devices that may be exported. Empty means "nothing".
    #[serde(default)]
    pub allow: Vec<String>,

    /// Deny list; takes precedence over `allow`.
    #[serde(default)]
    pub deny: Vec<String>,

    /// Devices to bind to `usbip-host` when the daemon starts.
    #[serde(default)]
    pub export: Vec<String>,

    /// Bind listed devices on demand when a client imports them.
    ///
    /// This unbinds the device from its current driver (e.g. `usbhid`) on the
    /// server, so the device stops working locally while exported. Enable it
    /// only for devices you intentionally want to share.
    #[serde(default)]
    pub auto_bind: bool,

    /// Release devices (and restore their original driver) when the client
    /// disconnects.
    #[serde(default = "default_true")]
    pub auto_unbind: bool,

    /// Run `modprobe` for `usbip-host` / `vhci-hcd` when missing.
    #[serde(default = "default_true")]
    pub modprobe: bool,

    /// Dynamically manage USBGuard temporary port guards and authorize devices
    /// after `usbip-host` binds them (USBGuard / Android ADB handoff).
    #[serde(default = "default_true")]
    pub auto_authorize: bool,

    /// Timeout for the USB/IP handshake (not for the data plane).
    #[serde(default = "default_timeout")]
    pub handshake_timeout_secs: u64,

    /// Maximum simultaneous control connections.
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,

    /// How often to poll `usbip_status` to notice a disconnected client.
    #[serde(default = "default_poll")]
    pub session_poll_secs: u64,

    /// Persist which devices we exported and how to restore their driver.
    #[serde(default = "default_state_file")]
    pub state_file: Option<PathBuf>,

    /// Optional logging level (`error`, `warn`, `info`, `debug`, `trace`).
    #[serde(default)]
    pub log_level: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("allow", &self.allow)
            .field("deny", &self.deny)
            .field("export", &self.export)
            .field("auto_bind", &self.auto_bind)
            .field("auto_unbind", &self.auto_unbind)
            .field("modprobe", &self.modprobe)
            .field("auto_authorize", &self.auto_authorize)
            .field("handshake_timeout_secs", &self.handshake_timeout_secs)
            .field("max_sessions", &self.max_sessions)
            .field("session_poll_secs", &self.session_poll_secs)
            .field("state_file", &self.state_file)
            .field("log_level", &self.log_level)
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            allow: Vec::new(),
            deny: Vec::new(),
            export: Vec::new(),
            auto_bind: false,
            auto_unbind: true,
            modprobe: true,
            auto_authorize: true,
            handshake_timeout_secs: default_timeout(),
            max_sessions: default_max_sessions(),
            session_poll_secs: default_poll(),
            state_file: default_state_file(),
            log_level: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let cfg: Config = parse_toml(&raw, path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        self.listen_addr()
            .with_context(|| format!("invalid listen address {:?}", self.listen))?;

        if self.allow.is_empty() {
            bail!("`allow` is empty: refusing to export every device by default; add busid patterns such as [\"1-2\"] or [\"*\"]");
        }
        if self.allow.iter().any(|p| p.is_empty()) {
            bail!("`allow` contains an empty pattern");
        }
        if self.max_sessions == 0 {
            bail!("`max_sessions` must be greater than zero");
        }
        if self.handshake_timeout_secs == 0 {
            bail!("`handshake_timeout_secs` must be greater than zero");
        }
        if self.session_poll_secs == 0 {
            bail!("`session_poll_secs` must be greater than zero");
        }
        Ok(())
    }

    pub fn listen_addr(&self) -> Result<SocketAddr> {
        self.listen
            .parse()
            .with_context(|| format!("expected IP:port, got {:?}", self.listen))
    }

    pub fn acl(&self) -> Acl {
        Acl::new(&self.allow, &self.deny)
    }

    /// Whether a local device is allowed by the ACL. `busid` and `vid:pid`
    /// are both matched.
    pub fn allows_device(&self, busid: &str, vid_pid: &str) -> bool {
        self.acl().allows([busid, vid_pid])
    }

    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or("info")
    }
}

fn default_listen() -> String {
    format!("0.0.0.0:{DEFAULT_PORT}")
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    10
}
fn default_max_sessions() -> usize {
    16
}
fn default_poll() -> u64 {
    2
}
fn default_state_file() -> Option<PathBuf> {
    Some(PathBuf::from("/run/usbflow/state.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
            allow: vec!["1-*".into()],
            ..Config::default()
        }
    }

    #[test]
    fn empty_allow_is_rejected() {
        let mut cfg = base();
        cfg.allow.clear();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn acl_matches_busid_and_vid_pid() {
        let mut cfg = base();
        cfg.allow = vec!["046d:*".into(), "2-1".into()];
        assert!(cfg.allows_device("1-2", "046d:c52b"));
        assert!(cfg.allows_device("2-1", "1234:5678"));
        assert!(!cfg.allows_device("1-2", "1234:5678"));
    }

    #[test]
    fn toml_error_does_not_leak_source_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let raw = "listen = \"0123456789abcdef0123456789abcdef\" broken\n";
        fs::write(&path, raw).unwrap();
        let err = Config::load(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("0123456789abcdef0123456789abcdef"));
        assert!(text.contains("invalid TOML"));
    }
}
