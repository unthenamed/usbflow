//! Interactive terminal UI for the node and client daemons.
//!
//! The TUI is a thin client over the same local JSON APIs used by the web
//! dashboards (`/api/state` and friends), so it can monitor and control the
//! daemons from the local machine or through an SSH tunnel without needing any
//! extra privileges.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::cursor;
use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{Frame, Terminal};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::client::Endpoint;
use crate::config::{parse_toml, AuthConfig, DEFAULT_MIN_TOKEN_LEN};
use crate::control::PortState;
use crate::peer_config::PeerConfig;
use crate::system;

const POLL_TIMEOUT: Duration = Duration::from_millis(1500);
const POST_TIMEOUT: Duration = Duration::from_secs(5);
const FLASH_SECS: u64 = 8;
const SERVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub struct TuiOptions {
    pub node_url: String,
    pub client_url: String,
    pub refresh: Duration,
    pub config_path: PathBuf,
}

/// Derive the send and receive role endpoints served by one peer dashboard.
pub fn peer_role_urls(base: &str) -> (String, String) {
    let base = base.trim().trim_end_matches('/');
    (format!("{base}/send"), format!("{base}/receive"))
}

/// Convert a configured `web_listen` address into a browsable URL.
pub fn url_from_listen(listen: &str) -> String {
    match listen.parse::<SocketAddr>() {
        Ok(addr) => {
            let host = match addr.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
                IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
                IpAddr::V4(ip) => ip.to_string(),
                IpAddr::V6(ip) => format!("[{ip}]"),
            };
            format!("http://{host}:{}", addr.port())
        }
        Err(_) => {
            let trimmed = listen.trim().trim_end_matches('/');
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                trimmed.to_string()
            } else {
                format!("http://{trimmed}")
            }
        }
    }
}

/// Read only `web_listen` from the peer config so the TUI can derive the
/// dashboard URL without requiring the token file to be readable.
pub fn web_url_from_config(path: &Path, default_url: &str) -> Result<String> {
    if !path.exists() {
        return Ok(default_url.to_string());
    }
    #[derive(Deserialize, Default)]
    struct WebOnly {
        #[serde(default)]
        web_listen: Option<String>,
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let parsed: WebOnly = parse_toml(&raw, path)?;
    Ok(parsed
        .web_listen
        .as_deref()
        .map(url_from_listen)
        .unwrap_or_else(|| default_url.to_string()))
}

#[derive(Clone, Debug)]
struct HttpEndpoint {
    url: String,
    host: String,
    port: u16,
    base_path: String,
}

impl HttpEndpoint {
    fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            bail!("URL is empty");
        }
        let rest = if let Some(idx) = trimmed.find("://") {
            let scheme = &trimmed[..idx];
            if !scheme.eq_ignore_ascii_case("http") {
                bail!("only http:// URLs are supported (use an SSH tunnel for HTTPS)");
            }
            &trimmed[idx + 3..]
        } else {
            trimmed
        };
        let (authority, base_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
            None => (rest, String::new()),
        };
        if authority.is_empty() {
            bail!("URL has no host: {input:?}");
        }
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let end = after_open
                .find(']')
                .with_context(|| format!("missing ']' in IPv6 URL {input:?}"))?;
            let host = &after_open[..end];
            let rest = &after_open[end + 1..];
            let port = if let Some(port) = rest.strip_prefix(':') {
                parse_port(port)?
            } else if rest.is_empty() {
                80
            } else {
                bail!("invalid URL authority {authority:?}");
            };
            (host.to_string(), port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            if host.contains(':') {
                bail!("IPv6 addresses must be wrapped in brackets: {input:?}");
            }
            if host.is_empty() {
                bail!("URL has no host: {input:?}");
            }
            (host.to_string(), parse_port(port)?)
        } else {
            (authority.to_string(), 80)
        };
        Ok(Self {
            url: format!("http://{authority}{base_path}"),
            host,
            port,
            base_path,
        })
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&serde_json::Value>,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let addrs: Vec<SocketAddr> = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .with_context(|| format!("cannot resolve {}", self.url))?
            .collect();
        let mut stream = None;
        let mut last_error = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(conn) => {
                    stream = Some(conn);
                    break;
                }
                Err(err) => last_error = Some(err),
            }
        }
        let mut stream = stream.ok_or_else(|| {
            anyhow::anyhow!(
                "cannot connect to {}: {}",
                self.url,
                last_error
                    .map(|err| err.to_string())
                    .unwrap_or_else(|| "no address".into())
            )
        })?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();

        let payload = match body {
            Some(value) => Some(serde_json::to_vec(value)?),
            None => None,
        };
        let target = format!("{}{}", self.base_path, path);
        let host_header = if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(bytes) = &payload {
            head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                bytes.len()
            ));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .with_context(|| format!("writing request to {}", self.url))?;
        if let Some(bytes) = &payload {
            stream
                .write_all(bytes)
                .with_context(|| format!("writing request body to {}", self.url))?;
        }
        stream.flush().ok();

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .with_context(|| format!("reading response from {}", self.url))?;
        parse_http_response(&raw, &self.url)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let body = self.request("GET", path, None, POLL_TIMEOUT)?;
        serde_json::from_slice(&body)
            .with_context(|| format!("invalid JSON from {}{}", self.url, path))
    }

    fn post_json(&self, path: &str, body: &serde_json::Value) -> Result<()> {
        self.request("POST", path, Some(body), POST_TIMEOUT)?;
        Ok(())
    }
}

fn parse_port(port: &str) -> Result<u16> {
    let port: u16 = port
        .parse()
        .with_context(|| format!("invalid port {port:?}"))?;
    if port == 0 {
        bail!("port must be greater than zero");
    }
    Ok(port)
}

fn parse_http_response(raw: &[u8], url: &str) -> Result<Vec<u8>> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .with_context(|| format!("malformed HTTP response from {url}"))?;
    let head = std::str::from_utf8(&raw[..split]).context("HTTP headers are not UTF-8")?;
    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("invalid HTTP status from {url}: {status_line:?}"))?;
    let body = &raw[split + 4..];
    if !(200..300).contains(&status) {
        let message = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|error| error.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
        bail!("HTTP {status} from {url}: {message}");
    }
    Ok(body.to_vec())
}

#[derive(Debug, Clone, Deserialize)]
struct NodeSnapshot {
    node: NodeMeta,
    ports: Vec<PortState>,
    clients: Vec<NodeClient>,
}

#[derive(Debug, Clone, Deserialize)]
struct NodeMeta {
    node_id: String,
    name: String,
    version: String,
    usbip_listen: String,
    #[serde(default)]
    advertise: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct NodeClient {
    endpoint: String,
    status: String,
    #[serde(default)]
    message: Option<String>,
    connected: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ClientSnapshot {
    auto_approve: bool,
    nodes: Vec<ClientNode>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClientNode {
    node_id: String,
    name: String,
    peer: String,
    connected: bool,
    status: String,
    enabled: bool,
    last_seen_secs: u64,
    ports: Vec<ClientPort>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClientPort {
    #[serde(flatten)]
    port: PortState,
    client_enabled: bool,
    attachment: Option<ClientAttachment>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClientAttachment {
    vhci_port: u32,
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    vid_pid: String,
}

struct Remote<T> {
    data: Option<T>,
    error: Option<String>,
}

impl<T> Default for Remote<T> {
    fn default() -> Self {
        Self {
            data: None,
            error: None,
        }
    }
}

enum Event {
    Node(Result<NodeSnapshot, String>),
    Client(Result<ClientSnapshot, String>),
    Action(Result<String, String>),
    Service(Result<String, String>),
    Clipboard(Result<String, String>),
}

struct ActionRequest {
    endpoint: HttpEndpoint,
    path: &'static str,
    body: serde_json::Value,
    error_label: String,
    success: String,
}

enum ActionJob {
    Http(ActionRequest),
    ApplyConfig {
        path: PathBuf,
    },
    StartDaemon {
        path: PathBuf,
    },
    StopDaemon {
        path: PathBuf,
    },
    ServiceStatus,
    GenerateToken {
        path: PathBuf,
        config_path: PathBuf,
        min_len: usize,
    },
    CopyToken {
        auth: AuthConfig,
    },
}

const DAEMON_SERVICE: &str = "usbflow-peer.service";
const SERVICE_CONFIG_PATH: &str = "/etc/usbflow/peer.toml";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Node,
    Client,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodePanel {
    Ports,
    Clients,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientPanel {
    Nodes,
    Ports,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigField {
    PeerId,
    Name,
    UsbipListen,
    Advertise,
    ControlListen,
    Peers,
    WebListen,
    StateDir,
    AutoApprove,
    AutoAttach,
    OfflineGrace,
    RetryMs,
    HandshakeTimeout,
    MaxSessions,
    SessionPoll,
    Modprobe,
    LogLevel,
    AuthRequired,
    AuthToken,
    AuthTokenFile,
    AuthMinLen,
}

const CONFIG_FIELDS: [ConfigField; 21] = [
    ConfigField::PeerId,
    ConfigField::Name,
    ConfigField::UsbipListen,
    ConfigField::Advertise,
    ConfigField::ControlListen,
    ConfigField::Peers,
    ConfigField::WebListen,
    ConfigField::StateDir,
    ConfigField::AutoApprove,
    ConfigField::AutoAttach,
    ConfigField::OfflineGrace,
    ConfigField::RetryMs,
    ConfigField::HandshakeTimeout,
    ConfigField::MaxSessions,
    ConfigField::SessionPoll,
    ConfigField::Modprobe,
    ConfigField::LogLevel,
    ConfigField::AuthRequired,
    ConfigField::AuthToken,
    ConfigField::AuthTokenFile,
    ConfigField::AuthMinLen,
];

impl ConfigField {
    fn label(self) -> &'static str {
        match self {
            Self::PeerId => "Peer ID",
            Self::Name => "Nama",
            Self::UsbipListen => "USB/IP listen",
            Self::Advertise => "Advertise",
            Self::ControlListen => "Kontrol listen",
            Self::Peers => "Peer tujuan",
            Self::WebListen => "Web listen",
            Self::StateDir => "State dir",
            Self::AutoApprove => "Auto-approve",
            Self::AutoAttach => "Auto-attach",
            Self::OfflineGrace => "Offline grace (detik)",
            Self::RetryMs => "Retry (ms)",
            Self::HandshakeTimeout => "Handshake timeout (detik)",
            Self::MaxSessions => "Max sessions",
            Self::SessionPoll => "Poll sesi (detik)",
            Self::Modprobe => "modprobe",
            Self::LogLevel => "Log level",
            Self::AuthRequired => "Auth wajib",
            Self::AuthToken => "Auth token",
            Self::AuthTokenFile => "Auth token file",
            Self::AuthMinLen => "Token min len",
        }
    }

    fn is_bool(self) -> bool {
        matches!(
            self,
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AuthRequired
        )
    }

    fn is_secret(self) -> bool {
        matches!(self, Self::AuthToken)
    }

    fn prompt(self) -> String {
        let suffix = match self {
            Self::AuthToken => " (kosongkan untuk menghapus)",
            Self::AuthTokenFile => " (kosongkan untuk memakai token inline)",
            Self::Peers => " (pisahkan dengan koma/spasi)",
            Self::Advertise => " (kosong = otomatis dari IP koneksi)",
            Self::LogLevel => " (error|warn|info|debug|trace, kosong = info)",
            _ => "",
        };
        format!("{}{suffix}", self.label())
    }

    fn display(self, cfg: &PeerConfig) -> String {
        match self {
            Self::PeerId => cfg.peer_id.clone().unwrap_or_else(|| cfg.peer_id()),
            Self::Name => cfg.name.clone().unwrap_or_else(|| cfg.name()),
            Self::UsbipListen => cfg.usbip_listen.clone(),
            Self::Advertise => cfg
                .advertise
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "(otomatis)".into()),
            Self::ControlListen => cfg.control_listen.clone(),
            Self::Peers => {
                if cfg.peers.is_empty() {
                    "(tidak ada)".into()
                } else {
                    cfg.peers.join(", ")
                }
            }
            Self::WebListen => cfg.web_listen.clone(),
            Self::StateDir => cfg.state_dir.display().to_string(),
            Self::AutoApprove => on_off(cfg.auto_approve),
            Self::AutoAttach => on_off(cfg.auto_attach),
            Self::OfflineGrace => cfg.offline_grace_secs.to_string(),
            Self::RetryMs => cfg.retry_ms.to_string(),
            Self::HandshakeTimeout => cfg.handshake_timeout_secs.to_string(),
            Self::MaxSessions => cfg.max_sessions.to_string(),
            Self::SessionPoll => cfg.session_poll_secs.to_string(),
            Self::Modprobe => on_off(cfg.modprobe),
            Self::LogLevel => cfg
                .log_level
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "info (default)".into()),
            Self::AuthRequired => on_off(cfg.auth.required),
            Self::AuthToken => {
                if cfg.auth.token.is_some() {
                    "••••••••".into()
                } else {
                    "(tidak diset)".into()
                }
            }
            Self::AuthTokenFile => cfg
                .auth
                .token_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(tidak diset)".into()),
            Self::AuthMinLen => cfg.auth.min_token_len.to_string(),
        }
    }

    fn edit_value(self, cfg: &PeerConfig) -> String {
        match self {
            Self::PeerId => cfg.peer_id.clone().unwrap_or_else(|| cfg.peer_id()),
            Self::Name => cfg.name.clone().unwrap_or_else(|| cfg.name()),
            Self::UsbipListen => cfg.usbip_listen.clone(),
            Self::Advertise => cfg.advertise.clone().unwrap_or_default(),
            Self::ControlListen => cfg.control_listen.clone(),
            Self::Peers => cfg.peers.join(", "),
            Self::WebListen => cfg.web_listen.clone(),
            Self::StateDir => cfg.state_dir.display().to_string(),
            Self::OfflineGrace => cfg.offline_grace_secs.to_string(),
            Self::RetryMs => cfg.retry_ms.to_string(),
            Self::HandshakeTimeout => cfg.handshake_timeout_secs.to_string(),
            Self::MaxSessions => cfg.max_sessions.to_string(),
            Self::SessionPoll => cfg.session_poll_secs.to_string(),
            Self::LogLevel => cfg.log_level.clone().unwrap_or_default(),
            Self::AuthToken => cfg.auth.token.clone().unwrap_or_default(),
            Self::AuthTokenFile => cfg
                .auth
                .token_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            Self::AuthMinLen => cfg.auth.min_token_len.to_string(),
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AuthRequired => {
                String::new()
            }
        }
    }

    fn toggle(self, cfg: &mut PeerConfig) -> bool {
        match self {
            Self::AutoApprove => {
                cfg.auto_approve = !cfg.auto_approve;
                true
            }
            Self::AutoAttach => {
                cfg.auto_attach = !cfg.auto_attach;
                true
            }
            Self::Modprobe => {
                cfg.modprobe = !cfg.modprobe;
                true
            }
            Self::AuthRequired => {
                cfg.auth.required = !cfg.auth.required;
                true
            }
            _ => false,
        }
    }

    fn apply(self, cfg: &mut PeerConfig, raw: &str) -> Result<(), String> {
        let value = raw.trim();
        match self {
            Self::PeerId => {
                if value.len() > 64
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                {
                    return Err(
                        "Peer ID harus 1-64 karakter [A-Za-z0-9._-] atau kosong untuk hostname"
                            .into(),
                    );
                }
                cfg.peer_id = non_empty(value);
                Ok(())
            }
            Self::Name => {
                cfg.name = non_empty(value);
                Ok(())
            }
            Self::UsbipListen => set_socket_addr(&mut cfg.usbip_listen, value, "USB/IP listen"),
            Self::Advertise => {
                if value.is_empty() {
                    cfg.advertise = None;
                    Ok(())
                } else {
                    Endpoint::parse(value)
                        .map_err(|err| format!("advertise tidak valid: {err:#}"))?;
                    cfg.advertise = Some(value.to_string());
                    Ok(())
                }
            }
            Self::ControlListen => {
                set_socket_addr(&mut cfg.control_listen, value, "Kontrol listen")
            }
            Self::Peers => {
                let mut peers = Vec::new();
                for part in value.split(|c: char| c == ',' || c.is_whitespace()) {
                    if part.is_empty() {
                        continue;
                    }
                    let endpoint = Endpoint::parse(part)
                        .map_err(|err| format!("peer {part:?} tidak valid: {err:#}"))?;
                    let shown = endpoint.display();
                    if !peers.contains(&shown) {
                        peers.push(shown);
                    }
                }
                cfg.peers = peers;
                Ok(())
            }
            Self::WebListen => set_socket_addr(&mut cfg.web_listen, value, "Web listen"),
            Self::StateDir => {
                if value.is_empty() {
                    return Err("State dir tidak boleh kosong".into());
                }
                cfg.state_dir = PathBuf::from(value);
                Ok(())
            }
            Self::OfflineGrace => {
                cfg.offline_grace_secs = parse_u64(value, "Offline grace", false)?;
                Ok(())
            }
            Self::RetryMs => {
                cfg.retry_ms = parse_u64(value, "Retry", true)?;
                Ok(())
            }
            Self::HandshakeTimeout => {
                cfg.handshake_timeout_secs = parse_u64(value, "Handshake timeout", true)?;
                Ok(())
            }
            Self::MaxSessions => {
                cfg.max_sessions = parse_usize(value, "Max sessions", true)?;
                Ok(())
            }
            Self::SessionPoll => {
                cfg.session_poll_secs = parse_u64(value, "Poll sesi", true)?;
                Ok(())
            }
            Self::LogLevel => {
                let level = value.to_ascii_lowercase();
                if level.is_empty() {
                    cfg.log_level = None;
                    return Ok(());
                }
                if !matches!(
                    level.as_str(),
                    "error" | "warn" | "info" | "debug" | "trace"
                ) {
                    return Err("Log level harus error, warn, info, debug, atau trace".into());
                }
                cfg.log_level = Some(level);
                Ok(())
            }
            Self::AuthToken => {
                if value.is_empty() {
                    cfg.auth.token = None;
                } else {
                    let min = DEFAULT_MIN_TOKEN_LEN.max(cfg.auth.min_token_len);
                    if value.len() < min {
                        return Err(format!(
                            "Auth token terlalu pendek ({} < {min} byte); gunakan `openssl rand -hex 32`",
                            value.len()
                        ));
                    }
                    cfg.auth.token = Some(value.to_string());
                    cfg.auth.token_file = None;
                }
                Ok(())
            }
            Self::AuthTokenFile => {
                if value.is_empty() {
                    cfg.auth.token_file = None;
                } else {
                    cfg.auth.token_file = Some(PathBuf::from(value));
                    cfg.auth.token = None;
                }
                Ok(())
            }
            Self::AuthMinLen => {
                let min = parse_usize(value, "Token min len", true)?;
                if min < DEFAULT_MIN_TOKEN_LEN {
                    return Err(format!(
                        "Token min len harus minimal {DEFAULT_MIN_TOKEN_LEN}"
                    ));
                }
                cfg.auth.min_token_len = min;
                Ok(())
            }
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AuthRequired => {
                Err("gunakan Space/Enter untuk mengubah pilihan on/off".into())
            }
        }
    }
}

fn on_off(value: bool) -> String {
    if value {
        "on".into()
    } else {
        "off".into()
    }
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn set_socket_addr(slot: &mut String, value: &str, label: &str) -> Result<(), String> {
    value
        .parse::<SocketAddr>()
        .map_err(|_| format!("{label} harus berupa IP:port, mis. 10.8.0.1:3241"))?;
    *slot = value.to_string();
    Ok(())
}

fn parse_u64(value: &str, label: &str, positive: bool) -> Result<u64, String> {
    let number: u64 = value
        .parse()
        .map_err(|_| format!("{label} harus berupa angka bulat"))?;
    if positive && number == 0 {
        return Err(format!("{label} harus lebih dari 0"));
    }
    Ok(number)
}

fn parse_usize(value: &str, label: &str, positive: bool) -> Result<usize, String> {
    let number: usize = value
        .parse()
        .map_err(|_| format!("{label} harus berupa angka bulat"))?;
    if positive && number == 0 {
        return Err(format!("{label} harus lebih dari 0"));
    }
    Ok(number)
}

struct ConfigEditor {
    path: PathBuf,
    draft: PeerConfig,
    exists: bool,
    dirty: bool,
    warning: Option<String>,
    selection: usize,
    /// The file exists but could not be parsed/read. Saving would clobber it,
    /// so the first `s` only asks for an explicit second confirmation.
    load_failed: bool,
    confirm_overwrite: bool,
}

impl ConfigEditor {
    fn load(path: PathBuf) -> Self {
        if !path.exists() {
            return Self {
                path,
                draft: PeerConfig::default(),
                exists: false,
                dirty: false,
                warning: None,
                selection: 0,
                load_failed: false,
                confirm_overwrite: false,
            };
        }
        match PeerConfig::load_unchecked(&path) {
            Ok(draft) => Self {
                path,
                draft,
                exists: true,
                dirty: false,
                warning: None,
                selection: 0,
                load_failed: false,
                confirm_overwrite: false,
            },
            Err(err) => Self {
                path,
                draft: PeerConfig::default(),
                exists: true,
                dirty: false,
                warning: Some(format!("config tidak bisa dibaca: {err:#}")),
                selection: 0,
                load_failed: true,
                confirm_overwrite: false,
            },
        }
    }

    fn save(&mut self) -> Result<(), String> {
        if self.load_failed && !self.confirm_overwrite {
            self.confirm_overwrite = true;
            return Err(
                "config yang ada tidak bisa dibaca; tekan s sekali lagi untuk menimpa".to_string(),
            );
        }
        self.confirm_overwrite = false;
        self.draft
            .save(&self.path)
            .map_err(|err| format!("{err:#}"))?;
        self.exists = true;
        self.dirty = false;
        self.warning = None;
        self.load_failed = false;
        Ok(())
    }

    fn status(&self) -> &'static str {
        if self.load_failed {
            "gagal dibaca"
        } else if self.dirty {
            "belum disimpan"
        } else if !self.exists {
            "belum ada file"
        } else {
            "tersimpan"
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputTarget {
    AddPeer,
    Config(ConfigField),
}

#[derive(Clone)]
struct InputState {
    prompt: String,
    value: String,
    secret: bool,
    target: InputTarget,
}

struct Flash {
    text: String,
    error: bool,
    expires_at: Instant,
}

struct App {
    node_endpoint: HttpEndpoint,
    client_endpoint: HttpEndpoint,
    peer: bool,
    editor: ConfigEditor,
    node: Remote<NodeSnapshot>,
    client: Remote<ClientSnapshot>,
    screen: Screen,
    node_panel: NodePanel,
    client_panel: ClientPanel,
    node_port_sel: usize,
    node_client_sel: usize,
    client_node_sel: usize,
    client_port_sel: usize,
    input: Option<InputState>,
    help: bool,
    flash: Option<Flash>,
    service_status: Option<String>,
    confirm_token_overwrite: Option<PathBuf>,
}

impl App {
    fn new(
        node_endpoint: HttpEndpoint,
        client_endpoint: HttpEndpoint,
        editor: ConfigEditor,
    ) -> Self {
        let initial_screen = if editor.exists && editor.warning.is_none() {
            Screen::Node
        } else {
            Screen::Settings
        };
        Self {
            node_endpoint,
            client_endpoint,
            peer: true,
            editor,
            node: Remote::default(),
            client: Remote::default(),
            screen: initial_screen,
            node_panel: NodePanel::Ports,
            client_panel: ClientPanel::Nodes,
            node_port_sel: 0,
            node_client_sel: 0,
            client_node_sel: 0,
            client_port_sel: 0,
            input: None,
            help: false,
            flash: None,
            service_status: None,
            confirm_token_overwrite: None,
        }
    }

    fn apply_event(&mut self, event: Event) {
        match event {
            Event::Node(Ok(snapshot)) => {
                self.node.data = Some(snapshot);
                self.node.error = None;
                self.clamp_selections();
            }
            Event::Node(Err(err)) => self.node.error = Some(err),
            Event::Client(Ok(snapshot)) => {
                self.client.data = Some(snapshot);
                self.client.error = None;
                self.clamp_selections();
            }
            Event::Client(Err(err)) => self.client.error = Some(err),
            Event::Action(Ok(message)) => self.set_flash(message, false),
            Event::Action(Err(message)) => self.set_flash(message, true),
            Event::Service(Ok(status)) => self.service_status = Some(status),
            Event::Service(Err(_)) => {
                self.service_status = Some("daemon: tidak diketahui".into());
            }
            Event::Clipboard(Ok(token)) => match write_clipboard(&token) {
                Ok(()) => self.set_flash(
                    "token disalin ke clipboard terminal (OSC 52); tempel di peer lain",
                    false,
                ),
                Err(err) => {
                    self.set_flash(format!("gagal menyalin token ke clipboard: {err}"), true)
                }
            },
            Event::Clipboard(Err(message)) => self.set_flash(message, true),
        }
    }

    fn set_flash(&mut self, text: impl Into<String>, error: bool) {
        self.flash = Some(Flash {
            text: text.into(),
            error,
            expires_at: Instant::now() + Duration::from_secs(FLASH_SECS),
        });
    }

    fn active_flash(&self) -> Option<&Flash> {
        self.flash
            .as_ref()
            .filter(|flash| flash.expires_at > Instant::now())
    }

    fn clamp_selections(&mut self) {
        let ports = self.node.data.as_ref().map_or(0, |node| node.ports.len());
        self.node_port_sel = clamp_index(self.node_port_sel, ports);
        let clients = self.node.data.as_ref().map_or(0, |node| node.clients.len());
        self.node_client_sel = clamp_index(self.node_client_sel, clients);

        let nodes = self.client.data.as_ref().map_or(0, |c| c.nodes.len());
        self.client_node_sel = clamp_index(self.client_node_sel, nodes);
        let client_ports = self
            .client
            .data
            .as_ref()
            .and_then(|c| c.nodes.get(self.client_node_sel))
            .map_or(0, |node| node.ports.len());
        self.client_port_sel = clamp_index(self.client_port_sel, client_ports);
    }

    fn dispatch(&mut self, tx: &Sender<ActionJob>, request: ActionRequest) {
        if tx.send(ActionJob::Http(request)).is_err() {
            self.set_flash("worker aksi berhenti", true);
        }
    }

    fn handle_key(
        &mut self,
        key: KeyEvent,
        action_tx: &Sender<ActionJob>,
        force_node: &AtomicBool,
        force_client: &AtomicBool,
    ) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char('c') && ctrl {
            return true;
        }
        let keep_overwrite_confirmation = self.screen == Screen::Settings
            && self.input.is_none()
            && !self.help
            && !ctrl
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('g');
        if !keep_overwrite_confirmation {
            self.confirm_token_overwrite = None;
        }

        if self.help {
            self.help = false;
            return false;
        }

        if self.input.is_some() {
            match key.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    if let Some(input) = self.input.take() {
                        self.submit_input(input, action_tx);
                    }
                }
                KeyCode::Backspace => {
                    if let Some(input) = &mut self.input {
                        input.value.pop();
                    }
                }
                KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                    if let Some(input) = &mut self.input {
                        if input.value.len() < 256 {
                            input.value.push(ch);
                        }
                    }
                }
                _ => {}
            }
            return false;
        }

        let code = key.code;
        if code == KeyCode::Char('q') {
            return true;
        }
        match code {
            KeyCode::Char('?') => {
                self.help = true;
                return false;
            }
            KeyCode::Char('1') => {
                self.screen = Screen::Node;
                return false;
            }
            KeyCode::Char('2') => {
                self.screen = Screen::Client;
                return false;
            }
            KeyCode::Char('3') => {
                self.screen = Screen::Settings;
                return false;
            }
            KeyCode::Char('s') => {
                self.save_config(action_tx);
                return false;
            }
            KeyCode::Char('r') => {
                force_node.store(true, Ordering::Relaxed);
                force_client.store(true, Ordering::Relaxed);
                return false;
            }
            KeyCode::Char('t') => {
                self.toggle_auto_approve(action_tx);
                return false;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                match self.screen {
                    Screen::Node => {
                        self.node_panel = match self.node_panel {
                            NodePanel::Ports => NodePanel::Clients,
                            NodePanel::Clients => NodePanel::Ports,
                        };
                    }
                    Screen::Client => {
                        self.client_panel = match self.client_panel {
                            ClientPanel::Nodes => ClientPanel::Ports,
                            ClientPanel::Ports => ClientPanel::Nodes,
                        };
                    }
                    Screen::Settings => {}
                }
                return false;
            }
            _ => {}
        }

        match self.screen {
            Screen::Node => self.handle_node_key(code, action_tx),
            Screen::Client => self.handle_client_key(code, action_tx),
            Screen::Settings => self.handle_settings_key(code, action_tx),
        }
        false
    }

    fn submit_input(&mut self, input: InputState, action_tx: &Sender<ActionJob>) {
        match input.target {
            InputTarget::AddPeer => {
                let value = input.value.trim().to_string();
                if value.is_empty() {
                    self.set_flash("endpoint tidak boleh kosong", true);
                    return;
                }
                if let Err(err) = Endpoint::parse(&value) {
                    self.set_flash(format!("endpoint tidak valid: {err:#}"), true);
                    return;
                }
                let target = "peer tujuan";
                let request = ActionRequest {
                    endpoint: self.node_endpoint.clone(),
                    path: "/api/clients",
                    body: serde_json::json!({ "action": "add", "endpoint": value }),
                    error_label: format!("tambah {target}"),
                    success: format!("{target} {value} ditambahkan"),
                };
                self.dispatch(action_tx, request);
            }
            InputTarget::Config(field) => match field.apply(&mut self.editor.draft, &input.value) {
                Ok(()) => {
                    self.editor.dirty = true;
                    self.editor.confirm_overwrite = false;
                    self.set_flash(
                        format!("{} diperbarui (tekan s untuk simpan)", field.label()),
                        false,
                    );
                }
                Err(err) => {
                    self.set_flash(err, true);
                    self.input = Some(input);
                }
            },
        }
    }

    fn save_config(&mut self, action_tx: &Sender<ActionJob>) {
        match self.editor.save() {
            Ok(()) => {
                let path = self.editor.path.clone();
                let display = path.display().to_string();
                if is_service_config(&path) {
                    self.set_flash(
                        format!("config disimpan ke {display}; menerapkan ulang daemon..."),
                        false,
                    );
                    if action_tx.send(ActionJob::ApplyConfig { path }).is_err() {
                        self.set_flash("worker aksi berhenti; daemon tidak dijalankan", true);
                    }
                } else {
                    self.set_flash(
                        format!(
                            "config disimpan ke {display} (config kustom: jalankan daemon dengan --config)"
                        ),
                        false,
                    );
                }
            }
            Err(err) => self.set_flash(format!("gagal menyimpan config: {err}"), true),
        }
    }

    fn start_daemon(&mut self, action_tx: &Sender<ActionJob>) {
        let path = self.editor.path.clone();
        if self.editor.dirty || self.editor.load_failed {
            self.set_flash(
                "ada perubahan config yang belum disimpan; tekan s untuk simpan & jalankan dulu",
                true,
            );
            return;
        }
        if !is_service_config(&path) {
            self.set_flash(
                "start/stop hanya untuk config default /etc/usbflow/peer.toml (service usbflow-peer)",
                true,
            );
            return;
        }
        if action_tx.send(ActionJob::StartDaemon { path }).is_err() {
            self.set_flash("worker aksi berhenti; daemon tidak dijalankan", true);
        }
    }

    fn stop_daemon(&mut self, action_tx: &Sender<ActionJob>) {
        let path = self.editor.path.clone();
        if !is_service_config(&path) {
            self.set_flash(
                "start/stop hanya untuk config default /etc/usbflow/peer.toml (service usbflow-peer)",
                true,
            );
            return;
        }
        if action_tx.send(ActionJob::StopDaemon { path }).is_err() {
            self.set_flash("worker aksi berhenti; daemon tidak dihentikan", true);
        }
    }

    fn generate_token_file(&mut self, action_tx: &Sender<ActionJob>) {
        if self.editor.draft.auth.token.is_some() && self.editor.draft.auth.token_file.is_some() {
            self.set_flash(
                "isi hanya salah satu Auth token atau Auth token file sebelum generate",
                true,
            );
            return;
        }
        let Some(path) = self.editor.draft.auth.token_file.clone() else {
            let message = if self.editor.draft.auth.token.is_some() {
                "sedang memakai Auth token inline; kosongkan field itu lalu isi Auth token file"
            } else {
                "isi Auth token file dulu (mis. /etc/usbflow/token) lalu tekan g"
            };
            self.set_flash(message, true);
            return;
        };
        let config_path = self.editor.path.clone();
        let exists = match validate_token_file_target(&path, &config_path) {
            Ok(exists) => exists,
            Err(err) => {
                self.set_flash(err, true);
                return;
            }
        };
        if exists && self.confirm_token_overwrite.as_deref() != Some(path.as_path()) {
            self.confirm_token_overwrite = Some(path.clone());
            self.set_flash(
                format!(
                    "token file {} sudah ada; tekan g sekali lagi untuk menimpa dengan token baru",
                    path.display()
                ),
                true,
            );
            return;
        }
        self.confirm_token_overwrite = None;
        let min_len = self.editor.draft.auth.min_token_len;
        if action_tx
            .send(ActionJob::GenerateToken {
                path,
                config_path,
                min_len,
            })
            .is_err()
        {
            self.set_flash("worker aksi berhenti; token tidak dibuat", true);
        }
    }

    fn copy_token(&mut self, action_tx: &Sender<ActionJob>) {
        let auth = self.editor.draft.auth.clone();
        if auth.token.is_none() && auth.token_file.is_none() {
            self.set_flash(
                "belum ada token; isi Auth token atau generate token file dulu",
                true,
            );
            return;
        }
        if action_tx.send(ActionJob::CopyToken { auth }).is_err() {
            self.set_flash("worker aksi berhenti; token tidak disalin", true);
        }
    }

    fn handle_settings_key(&mut self, code: KeyCode, action_tx: &Sender<ActionJob>) {
        let len = CONFIG_FIELDS.len();
        match code {
            KeyCode::Char('p') => self.start_daemon(action_tx),
            KeyCode::Char('x') => self.stop_daemon(action_tx),
            KeyCode::Char('g') => self.generate_token_file(action_tx),
            KeyCode::Char('c') => self.copy_token(action_tx),
            KeyCode::Up | KeyCode::Char('k') => {
                self.editor.selection = move_selection(self.editor.selection, len, -1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.editor.selection = move_selection(self.editor.selection, len, 1);
            }
            KeyCode::Home => self.editor.selection = 0,
            KeyCode::End => self.editor.selection = len.saturating_sub(1),
            KeyCode::Char(' ') | KeyCode::Enter => {
                let field = CONFIG_FIELDS[self.editor.selection.min(len - 1)];
                if field.is_bool() {
                    if field.toggle(&mut self.editor.draft) {
                        self.editor.dirty = true;
                        self.editor.confirm_overwrite = false;
                        let value = field.display(&self.editor.draft);
                        self.set_flash(
                            format!("{}: {value} (tekan s untuk simpan)", field.label()),
                            false,
                        );
                    }
                } else {
                    self.input = Some(InputState {
                        prompt: field.prompt(),
                        value: field.edit_value(&self.editor.draft),
                        secret: field.is_secret(),
                        target: InputTarget::Config(field),
                    });
                }
            }
            _ => {}
        }
    }

    fn toggle_auto_approve(&mut self, action_tx: &Sender<ActionJob>) {
        let Some(client) = &self.client.data else {
            let role = if self.peer { "terima" } else { "client" };
            self.set_flash(format!("data {role} belum tersedia"), true);
            return;
        };
        let enabled = !client.auto_approve;
        let request = ActionRequest {
            endpoint: self.client_endpoint.clone(),
            path: "/api/settings",
            body: serde_json::json!({ "auto_approve": enabled }),
            error_label: "ubah auto-approve".into(),
            success: format!(
                "auto-approve {}",
                if enabled {
                    "diaktifkan"
                } else {
                    "dinonaktifkan"
                }
            ),
        };
        self.dispatch(action_tx, request);
    }

    fn handle_node_key(&mut self, code: KeyCode, action_tx: &Sender<ActionJob>) {
        match self.node_panel {
            NodePanel::Ports => {
                let len = self.node.data.as_ref().map_or(0, |node| node.ports.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.node_port_sel = move_selection(self.node_port_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.node_port_sel = move_selection(self.node_port_sel, len, 1);
                    }
                    KeyCode::Home => self.node_port_sel = 0,
                    KeyCode::End => self.node_port_sel = len.saturating_sub(1),
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        let Some(port) = self
                            .node
                            .data
                            .as_ref()
                            .and_then(|node| node.ports.get(self.node_port_sel))
                        else {
                            self.set_flash("tidak ada port terpilih", true);
                            return;
                        };
                        let busid = port.busid.clone();
                        let enabled = !port.enabled;
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/ports",
                            body: serde_json::json!({ "busid": busid, "enabled": enabled }),
                            error_label: format!("ubah port {busid}"),
                            success: format!(
                                "port {busid} {}",
                                if enabled {
                                    "diaktifkan"
                                } else {
                                    "dinonaktifkan"
                                }
                            ),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
            NodePanel::Clients => {
                let len = self.node.data.as_ref().map_or(0, |node| node.clients.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.node_client_sel = move_selection(self.node_client_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.node_client_sel = move_selection(self.node_client_sel, len, 1);
                    }
                    KeyCode::Home => self.node_client_sel = 0,
                    KeyCode::End => self.node_client_sel = len.saturating_sub(1),
                    KeyCode::Char('a') => {
                        let prompt = if self.peer {
                            "Endpoint peer tujuan (host:port), mis. 10.8.0.2:3241"
                        } else {
                            "Endpoint client (host:port), mis. 10.8.0.2:3241"
                        };
                        self.input = Some(InputState {
                            prompt: prompt.into(),
                            value: String::new(),
                            secret: false,
                            target: InputTarget::AddPeer,
                        });
                    }
                    KeyCode::Char('d') | KeyCode::Delete => {
                        let Some(client) = self
                            .node
                            .data
                            .as_ref()
                            .and_then(|node| node.clients.get(self.node_client_sel))
                        else {
                            let what = if self.peer { "peer tujuan" } else { "client" };
                            self.set_flash(format!("tidak ada {what} terpilih"), true);
                            return;
                        };
                        let endpoint = client.endpoint.clone();
                        let target = if self.peer { "peer tujuan" } else { "client" };
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/clients",
                            body: serde_json::json!({
                                "action": "remove",
                                "endpoint": endpoint,
                            }),
                            error_label: format!("hapus {target} {endpoint}"),
                            success: format!("{target} {endpoint} dihapus"),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_client_key(&mut self, code: KeyCode, action_tx: &Sender<ActionJob>) {
        match self.client_panel {
            ClientPanel::Nodes => {
                let len = self.client.data.as_ref().map_or(0, |c| c.nodes.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        let next = move_selection(self.client_node_sel, len, -1);
                        if next != self.client_node_sel {
                            self.client_node_sel = next;
                            self.client_port_sel = 0;
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        let next = move_selection(self.client_node_sel, len, 1);
                        if next != self.client_node_sel {
                            self.client_node_sel = next;
                            self.client_port_sel = 0;
                        }
                    }
                    KeyCode::Home => {
                        self.client_node_sel = 0;
                        self.client_port_sel = 0;
                    }
                    KeyCode::End => {
                        self.client_node_sel = len.saturating_sub(1);
                        self.client_port_sel = 0;
                    }
                    KeyCode::Char('a') => {
                        let label = if self.peer {
                            "peer disetujui"
                        } else {
                            "node disetujui"
                        };
                        self.node_action(action_tx, "approve", label);
                    }
                    KeyCode::Char('x') => {
                        let label = if self.peer {
                            "peer ditolak"
                        } else {
                            "node ditolak"
                        };
                        self.node_action(action_tx, "reject", label);
                    }
                    KeyCode::Char(' ') | KeyCode::Char('e') => {
                        let Some(node) = self.selected_client_node() else {
                            let what = if self.peer { "peer" } else { "node" };
                            self.set_flash(format!("tidak ada {what} terpilih"), true);
                            return;
                        };
                        let (action, label) = if node.enabled {
                            ("disable", "nonaktifkan")
                        } else {
                            ("enable", "aktifkan")
                        };
                        self.node_action(action_tx, action, label);
                    }
                    KeyCode::Char('d') => {
                        self.node_action(action_tx, "detach", "detach semua device");
                    }
                    _ => {}
                }
            }
            ClientPanel::Ports => {
                let len = self
                    .client
                    .data
                    .as_ref()
                    .and_then(|c| c.nodes.get(self.client_node_sel))
                    .map_or(0, |node| node.ports.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.client_port_sel = move_selection(self.client_port_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.client_port_sel = move_selection(self.client_port_sel, len, 1);
                    }
                    KeyCode::Home => self.client_port_sel = 0,
                    KeyCode::End => self.client_port_sel = len.saturating_sub(1),
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        let Some(node) = self.selected_client_node() else {
                            let what = if self.peer { "peer" } else { "node" };
                            self.set_flash(format!("tidak ada {what} terpilih"), true);
                            return;
                        };
                        let Some(port) = node.ports.get(self.client_port_sel) else {
                            self.set_flash("tidak ada port terpilih", true);
                            return;
                        };
                        let node_id = node.node_id.clone();
                        let busid = port.port.busid.clone();
                        let enabled = !port.client_enabled;
                        let request = ActionRequest {
                            endpoint: self.client_endpoint.clone(),
                            path: "/api/ports",
                            body: serde_json::json!({
                                "node_id": node_id,
                                "busid": busid,
                                "enabled": enabled,
                            }),
                            error_label: format!("ubah port {node_id}/{busid}"),
                            success: format!(
                                "port {busid} {}",
                                if enabled {
                                    "di-attach (on)"
                                } else {
                                    "di-detach (off)"
                                }
                            ),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
        }
    }

    fn selected_client_node(&self) -> Option<&ClientNode> {
        self.client
            .data
            .as_ref()
            .and_then(|client| client.nodes.get(self.client_node_sel))
    }

    fn node_action(&mut self, tx: &Sender<ActionJob>, action: &str, label: &str) {
        let Some(node) = self.selected_client_node() else {
            let what = if self.peer { "peer" } else { "node" };
            self.set_flash(format!("tidak ada {what} terpilih"), true);
            return;
        };
        let node_id = node.node_id.clone();
        let request = ActionRequest {
            endpoint: self.client_endpoint.clone(),
            path: "/api/nodes",
            body: serde_json::json!({ "node_id": node_id, "action": action }),
            error_label: format!("{label} {node_id}"),
            success: format!("{label}: {node_id}"),
        };
        self.dispatch(tx, request);
    }
}

fn clamp_index(selection: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        selection.min(len - 1)
    }
}

fn move_selection(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let next = current as isize + delta;
    next.clamp(0, len as isize - 1) as usize
}

fn spawn_poller<T, F>(
    endpoint: HttpEndpoint,
    tx: Sender<Event>,
    force: Arc<AtomicBool>,
    refresh: Duration,
    make_event: F,
) -> Result<()>
where
    T: DeserializeOwned + Send + 'static,
    F: Fn(Result<T, String>) -> Event + Send + 'static,
{
    thread::Builder::new()
        .name("usbflow-tui-poll".into())
        .spawn(move || loop {
            let result = endpoint
                .get_json::<T>("/api/state")
                .map_err(|err| format!("{err:#}"));
            if tx.send(make_event(result)).is_err() {
                break;
            }
            let started = Instant::now();
            loop {
                if force.swap(false, Ordering::Relaxed) {
                    break;
                }
                if started.elapsed() >= refresh {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        })
        .context("cannot spawn TUI poller")?;
    Ok(())
}

fn spawn_action_worker(rx: Receiver<ActionJob>, tx: Sender<Event>) -> Result<()> {
    thread::Builder::new()
        .name("usbflow-tui-action".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                let event = match job {
                    ActionJob::Http(request) => Event::Action(
                        request
                            .endpoint
                            .post_json(request.path, &request.body)
                            .map(|()| request.success)
                            .map_err(|err| format!("{}: {err:#}", request.error_label)),
                    ),
                    ActionJob::ApplyConfig { path } => Event::Action(apply_saved_config(&path)),
                    ActionJob::StartDaemon { path } => Event::Action(start_service_daemon(&path)),
                    ActionJob::StopDaemon { path } => Event::Action(stop_service_daemon(&path)),
                    ActionJob::ServiceStatus => Event::Service(service_status()),
                    ActionJob::GenerateToken {
                        path,
                        config_path,
                        min_len,
                    } => Event::Action(generate_token_file(&path, &config_path, min_len)),
                    ActionJob::CopyToken { auth } => {
                        Event::Clipboard(read_token_for_clipboard(&auth))
                    }
                };
                if tx.send(event).is_err() {
                    break;
                }
            }
        })
        .context("cannot spawn TUI action worker")?;
    Ok(())
}

fn is_service_config(path: &Path) -> bool {
    let service_config = Path::new(SERVICE_CONFIG_PATH);
    if path == service_config {
        return true;
    }
    match (fs::canonicalize(path), fs::canonicalize(service_config)) {
        (Ok(path), Ok(service_config)) => path == service_config,
        _ => false,
    }
}

fn command_failure(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("exit status {}", output.status)
    } else {
        stderr.to_string()
    }
}

fn systemctl_output(args: &[&str]) -> Result<Output, String> {
    Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|err| format!("systemctl tidak dapat dijalankan: {err}"))
}

fn systemctl_word(args: &[&str]) -> Result<String, String> {
    let output = systemctl_output(args)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(word) = stdout.split_whitespace().next() {
        return Ok(word.to_string());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(word) = stderr.split_whitespace().next() {
        return Ok(word.to_string());
    }
    Ok(format!("exit {}", output.status))
}

fn ensure_service_running() -> Result<(), String> {
    let enable = systemctl_output(&["enable", DAEMON_SERVICE])?;
    if !enable.status.success() {
        return Err(format!(
            "gagal enable {DAEMON_SERVICE}: {}",
            command_failure(&enable)
        ));
    }

    let restart = systemctl_output(&["restart", DAEMON_SERVICE])?;
    if !restart.status.success() {
        return Err(format!(
            "gagal menjalankan {DAEMON_SERVICE}: {}",
            command_failure(&restart)
        ));
    }

    // `systemctl restart` can return before a Type=simple unit exits on a
    // startup error; check briefly so the TUI reports a failed start.
    for _ in 0..10 {
        if systemctl_output(&["is-active", "--quiet", DAEMON_SERVICE])
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "{DAEMON_SERVICE} tidak aktif; cek `journalctl -u {DAEMON_SERVICE}`"
    ))
}

fn apply_saved_config(path: &Path) -> Result<String, String> {
    if !is_service_config(path) {
        return Ok(
            "config kustom disimpan; jalankan daemon dengan --config untuk config ini".to_string(),
        );
    }
    // Validate fully (including token/token_file) before touching a running
    // daemon, so a half-written config cannot take down a healthy service.
    PeerConfig::load(path).map_err(|err| {
        format!(
            "config disimpan, tetapi daemon belum dijalankan karena config belum valid: {err:#}"
        )
    })?;

    ensure_service_running().map_err(|err| format!("config disimpan, tetapi {err}"))?;
    Ok(format!(
        "config disimpan; daemon {DAEMON_SERVICE} dijalankan ulang dan aktif"
    ))
}

fn start_service_daemon(path: &Path) -> Result<String, String> {
    if !is_service_config(path) {
        return Err(
            "start/stop hanya untuk config default /etc/usbflow/peer.toml (service usbflow-peer)"
                .to_string(),
        );
    }
    PeerConfig::load(path).map_err(|err| {
        format!("tidak dapat menjalankan daemon karena config belum valid: {err:#}")
    })?;
    ensure_service_running().map_err(|err| format!("gagal menjalankan daemon: {err}"))?;
    Ok(format!(
        "daemon {DAEMON_SERVICE} dijalankan ulang dan aktif"
    ))
}

fn stop_service_daemon(path: &Path) -> Result<String, String> {
    if !is_service_config(path) {
        return Err(
            "start/stop hanya untuk config default /etc/usbflow/peer.toml (service usbflow-peer)"
                .to_string(),
        );
    }
    let stop = systemctl_output(&["stop", DAEMON_SERVICE])?;
    if !stop.status.success() {
        return Err(format!(
            "gagal menghentikan {DAEMON_SERVICE}: {}",
            command_failure(&stop)
        ));
    }
    Ok(format!(
        "daemon {DAEMON_SERVICE} dihentikan (service tetap enabled; tekan p untuk start)"
    ))
}

fn service_status() -> Result<String, String> {
    let active = systemctl_word(&["is-active", DAEMON_SERVICE])?;
    let enabled = systemctl_word(&["is-enabled", DAEMON_SERVICE])?;
    if enabled == "not-found" {
        return Ok("daemon: belum terpasang".into());
    }
    Ok(format!("daemon: {active} ({enabled})"))
}

fn generate_random_token(min_len: usize) -> Result<String, String> {
    let min_len = min_len.max(DEFAULT_MIN_TOKEN_LEN);
    if min_len > crate::auth::MAX_TOKEN_LEN {
        return Err(format!(
            "Token min len {min_len} melebihi batas {} byte",
            crate::auth::MAX_TOKEN_LEN
        ));
    }
    let bytes_len = min_len.div_ceil(2).max(32);
    let mut bytes = vec![0u8; bytes_len];
    let mut file = fs::File::open("/dev/urandom")
        .map_err(|err| format!("tidak dapat membuka /dev/urandom: {err}"))?;
    file.read_exact(&mut bytes)
        .map_err(|err| format!("tidak dapat membaca /dev/urandom: {err}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn paths_alias(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn validate_token_file_target(path: &Path, config_path: &Path) -> Result<bool, String> {
    if path.as_os_str().is_empty() {
        return Err("path Auth token file kosong".into());
    }
    if paths_alias(path, config_path) {
        return Err(format!(
            "Auth token file tidak boleh sama dengan file config {}",
            config_path.display()
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(format!(
            "token file {} bukan file biasa; pilih path file lain",
            path.display()
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "tidak dapat memeriksa token file {}: {err}",
            path.display()
        )),
    }
}

fn generate_token_file(path: &Path, config_path: &Path, min_len: usize) -> Result<String, String> {
    validate_token_file_target(path, config_path)?;
    let token = generate_random_token(min_len)?;
    let body = format!("{token}\n");
    system::write_file_atomic(path, body.as_bytes(), 0o600)
        .map_err(|err| format!("gagal menulis token file {}: {err:#}", path.display()))?;
    Ok(format!(
        "token baru ditulis ke {} (mode 0600); tekan c untuk menyalin, lalu s untuk simpan config & jalankan",
        path.display()
    ))
}

fn read_token_for_clipboard(auth: &AuthConfig) -> Result<String, String> {
    let token = auth
        .resolved_token()
        .map_err(|err| format!("gagal membaca token: {err:#}"))?;
    token.ok_or_else(|| "belum ada token; isi Auth token atau generate token file dulu".into())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn osc52_sequence(token: &str) -> Vec<u8> {
    format!("\x1b]52;c;{}\x07", base64_encode(token.as_bytes())).into_bytes()
}

fn write_clipboard(token: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&osc52_sequence(token))?;
    out.flush()
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, cursor::Show);
    }
}

pub fn run(options: TuiOptions) -> Result<()> {
    let node_endpoint = HttpEndpoint::parse(&options.node_url)
        .with_context(|| format!("invalid node dashboard URL {:?}", options.node_url))?;
    let client_endpoint = HttpEndpoint::parse(&options.client_url)
        .with_context(|| format!("invalid client dashboard URL {:?}", options.client_url))?;

    enable_raw_mode().context("cannot enable terminal raw mode")?;
    if let Err(err) = execute!(io::stdout(), EnterAlternateScreen, cursor::Hide) {
        let _ = disable_raw_mode();
        return Err(err).context("cannot enter alternate screen");
    }
    let _terminal_guard = TerminalGuard;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;

    let (event_tx, event_rx) = mpsc::channel();
    let (action_tx, action_rx) = mpsc::channel();
    let force_node = Arc::new(AtomicBool::new(false));
    let force_client = Arc::new(AtomicBool::new(false));
    let service_config = is_service_config(&options.config_path);

    spawn_poller(
        node_endpoint.clone(),
        event_tx.clone(),
        Arc::clone(&force_node),
        options.refresh,
        Event::Node,
    )?;
    spawn_poller(
        client_endpoint.clone(),
        event_tx.clone(),
        Arc::clone(&force_client),
        options.refresh,
        Event::Client,
    )?;
    spawn_action_worker(action_rx, event_tx)?;

    let editor = ConfigEditor::load(options.config_path);
    let mut app = App::new(node_endpoint, client_endpoint, editor);
    if let Some(warning) = app.editor.warning.clone() {
        app.set_flash(warning, true);
    }
    if service_config {
        let _ = action_tx.send(ActionJob::ServiceStatus);
    }
    let mut last_service_poll = Instant::now();
    loop {
        while let Ok(event) = event_rx.try_recv() {
            let was_action = matches!(event, Event::Action(_));
            app.apply_event(event);
            if was_action {
                force_node.store(true, Ordering::Relaxed);
                force_client.store(true, Ordering::Relaxed);
                if service_config {
                    let _ = action_tx.send(ActionJob::ServiceStatus);
                }
            }
        }
        if service_config && last_service_poll.elapsed() >= SERVICE_POLL_INTERVAL {
            let _ = action_tx.send(ActionJob::ServiceStatus);
            last_service_poll = Instant::now();
        }
        terminal.draw(|frame| draw(frame, &app))?;

        if event::poll(Duration::from_millis(100))? {
            if let CrosstermEvent::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press
                    && app.handle_key(key, &action_tx, &force_node, &force_client)
                {
                    break;
                }
            }
        }
    }
    drop(terminal);
    Ok(())
}

fn muted() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn highlight_style(focused: bool) -> Style {
    let style = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    if focused {
        style.bg(Color::Blue)
    } else {
        style.bg(Color::DarkGray)
    }
}

fn border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        muted()
    }
}

fn yes_style(value: bool) -> Style {
    if value {
        Style::default().fg(Color::Green)
    } else {
        muted()
    }
}

fn status_style(status: &str) -> Style {
    match status {
        "approved" | "attached" | "connected" => Style::default().fg(Color::Green),
        "pending" | "connecting" | "busy" => Style::default().fg(Color::Yellow),
        "rejected" | "error" => Style::default().fg(Color::Red),
        _ => muted(),
    }
}

fn connection_badge<T>(remote: &Remote<T>) -> (&'static str, Style) {
    if remote.error.is_some() {
        (
            "offline",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    } else if remote.data.is_some() {
        (
            "online",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        ("connecting", Style::default().fg(Color::Yellow))
    }
}

fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < 40 || area.height < 12 {
        let text =
            "Terminal terlalu kecil untuk usbflow TUI (minimal 40x12). Tekan q untuk keluar.";
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(Color::Yellow))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let header = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let body = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(1),
    };
    render_header(frame, header, app);
    match app.screen {
        Screen::Node => render_node_screen(frame, body, app),
        Screen::Client => render_client_screen(frame, body, app),
        Screen::Settings => render_settings_screen(frame, body, app),
    }
    if app.help {
        render_help(frame, area, app.peer);
    }
    if let Some(input) = &app.input {
        render_input(frame, area, input);
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let tab = |label: &str, active: bool| {
        if active {
            Span::styled(
                label.to_string(),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(label.to_string(), Style::default().fg(Color::Gray))
        }
    };
    let (node_text, node_style) = connection_badge(&app.node);
    let (client_text, client_style) = connection_badge(&app.client);
    let (node_label, client_label, node_role, client_role) = if app.peer {
        ("[1] Kirim", "[2] Terima", "kirim: ", "terima: ")
    } else {
        ("[1] Node", "[2] Client", "node: ", "client: ")
    };
    let line = Line::from(vec![
        Span::styled(
            " usbflow ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        tab(node_label, app.screen == Screen::Node),
        Span::raw(" "),
        tab(client_label, app.screen == Screen::Client),
        Span::raw(" "),
        tab(
            if app.editor.dirty {
                "[3] Atur*"
            } else {
                "[3] Atur"
            },
            app.screen == Screen::Settings,
        ),
        Span::raw("  │  "),
        Span::styled(node_role, muted()),
        Span::styled(node_text, node_style),
        Span::raw("  "),
        Span::styled(client_role, muted()),
        Span::styled(client_text, client_style),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_node_screen(frame: &mut Frame, area: Rect, app: &App) {
    let role = if app.peer { "kirim" } else { "node" };
    let role_title = if app.peer { "Kirim" } else { "Node" };
    let Some(snapshot) = &app.node.data else {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(2),
        ])
        .split(area);
        render_summary_line(
            frame,
            chunks[0],
            format!("{role}  {}", app.node_endpoint.url),
            app.node.error.as_deref(),
        );
        render_unavailable(
            frame,
            chunks[1],
            role_title,
            &app.node_endpoint.url,
            app.node.error.as_deref(),
        );
        render_footer(frame, chunks[2], app);
        return;
    };

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Length(2),
    ])
    .split(area);

    let advertise = snapshot
        .node
        .advertise
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| format!("  advertise={value}"))
        .unwrap_or_default();
    render_summary_line(
        frame,
        chunks[0],
        format!(
            "{role}  {} ({})  v{}  usbip={}{}",
            snapshot.node.name,
            snapshot.node.node_id,
            snapshot.node.version,
            snapshot.node.usbip_listen,
            advertise
        ),
        app.node.error.as_deref(),
    );
    render_node_ports(frame, chunks[1], app, snapshot);
    render_node_detail(frame, chunks[2], app, snapshot);
    render_node_clients(frame, chunks[3], app, snapshot);
    render_footer(frame, chunks[4], app);
}

fn render_summary_line(frame: &mut Frame, area: Rect, text: String, error: Option<&str>) {
    let mut spans = vec![Span::raw(text)];
    if let Some(err) = error {
        spans.push(Span::styled(
            format!("  ! {err}"),
            Style::default().fg(Color::Red),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_node_ports(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let focused = app.node_panel == NodePanel::Ports;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(format!(" Port USB ({}) ", snapshot.ports.len()));
    if snapshot.ports.is_empty() {
        frame.render_widget(
            Paragraph::new("Tidak ada port USB fisik terdeteksi.")
                .style(muted())
                .block(block),
            area,
        );
        return;
    }
    let header = Row::new(vec![
        "ON", "BUSID", "PRS", "EXP", "USE", "VID:PID", "SPEED", "PRODUCT",
    ])
    .style(muted().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snapshot
        .ports
        .iter()
        .map(|port| {
            let device = port.device.as_ref();
            let mut product = device
                .and_then(|dev| dev.product.clone())
                .unwrap_or_else(|| {
                    if port.is_hub {
                        "(hub)".into()
                    } else {
                        "-".into()
                    }
                });
            if port.error.is_some() {
                product.push_str(" !");
            }
            Row::new(vec![
                Cell::from(if port.enabled { "on" } else { "off" }).style(yes_style(port.enabled)),
                Cell::from(port.busid.clone()).style(if port.error.is_some() {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                }),
                Cell::from(if port.present { "yes" } else { "-" }).style(yes_style(port.present)),
                Cell::from(if port.exported { "yes" } else { "-" }).style(yes_style(port.exported)),
                Cell::from(if port.in_use { "yes" } else { "-" }).style(yes_style(port.in_use)),
                Cell::from(
                    device
                        .map(|dev| dev.vid_pid.clone())
                        .unwrap_or_else(|| "-".into()),
                ),
                Cell::from(
                    device
                        .map(|dev| dev.speed.clone())
                        .unwrap_or_else(|| "-".into()),
                ),
                Cell::from(product),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(3),
        Constraint::Length(8),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(9),
        Constraint::Length(7),
        Constraint::Min(8),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(highlight_style(focused));
    let mut state = TableState::default();
    state.select(Some(app.node_port_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_node_detail(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let Some(port) = snapshot.ports.get(app.node_port_sel) else {
        return;
    };
    let mut spans = vec![Span::styled(
        format!(" {} ", port.busid),
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(device) = &port.device {
        spans.push(Span::raw(format!(
            " {} {}",
            device.vid_pid,
            device.product.as_deref().unwrap_or("")
        )));
        if let Some(serial) = device.serial.as_deref().filter(|value| !value.is_empty()) {
            spans.push(Span::styled(format!("  serial={serial}"), muted()));
        }
        spans.push(Span::styled(
            format!(
                "  bus {} dev {} iface {}",
                device.busnum, device.devnum, device.interfaces
            ),
            muted(),
        ));
    } else {
        spans.push(Span::styled(" (port kosong)", muted()));
    }
    if port.is_hub {
        spans.push(Span::styled("  [hub]", muted()));
    }
    if let Some(error) = &port.error {
        spans.push(Span::styled(
            format!("  error: {error}"),
            Style::default().fg(Color::Red),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_node_clients(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let focused = app.node_panel == NodePanel::Clients;
    let title = if app.peer {
        "Peer tujuan"
    } else {
        "Client control"
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(format!(" {title} ({}) ", snapshot.clients.len()));
    if snapshot.clients.is_empty() {
        let empty = if app.peer {
            "Belum ada peer tujuan. Tekan a untuk menambah endpoint control peer."
        } else {
            "Belum ada client. Tekan a untuk menambah endpoint control."
        };
        frame.render_widget(Paragraph::new(empty).style(muted()).block(block), area);
        return;
    }
    let header = Row::new(vec!["ENDPOINT", "STATUS", "LINK", "MESSAGE"])
        .style(muted().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snapshot
        .clients
        .iter()
        .map(|client| {
            Row::new(vec![
                Cell::from(client.endpoint.clone()),
                Cell::from(client.status.clone()).style(status_style(&client.status)),
                Cell::from(if client.connected { "yes" } else { "no" })
                    .style(yes_style(client.connected)),
                Cell::from(client.message.clone().unwrap_or_default()).style(muted()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(26),
        Constraint::Length(10),
        Constraint::Length(5),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(highlight_style(focused));
    let mut state = TableState::default();
    state.select(Some(app.node_client_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_screen(frame: &mut Frame, area: Rect, app: &App) {
    let role = if app.peer { "terima" } else { "client" };
    let role_title = if app.peer { "Terima" } else { "Client" };
    let Some(snapshot) = &app.client.data else {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(2),
        ])
        .split(area);
        render_summary_line(
            frame,
            chunks[0],
            format!("{role}  {}", app.client_endpoint.url),
            app.client.error.as_deref(),
        );
        render_unavailable(
            frame,
            chunks[1],
            role_title,
            &app.client_endpoint.url,
            app.client.error.as_deref(),
        );
        render_footer(frame, chunks[2], app);
        return;
    };

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Min(6),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .split(area);

    let online = snapshot.nodes.iter().filter(|node| node.connected).count();
    render_summary_line(
        frame,
        chunks[0],
        format!(
            "{role}  auto-approve={}  {}={} (online {})",
            if snapshot.auto_approve { "on" } else { "off" },
            if app.peer { "peer" } else { "node" },
            snapshot.nodes.len(),
            online
        ),
        app.client.error.as_deref(),
    );
    render_client_nodes(frame, chunks[1], app, snapshot);
    render_client_ports(frame, chunks[2], app, snapshot);
    render_client_detail(frame, chunks[3], app, snapshot);
    render_footer(frame, chunks[4], app);
}

fn render_client_nodes(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let focused = app.client_panel == ClientPanel::Nodes;
    let title = if app.peer { "Peer" } else { "Node" };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(format!(" {title} ({}) ", snapshot.nodes.len()));
    if snapshot.nodes.is_empty() {
        let empty = if app.peer {
            "Belum ada peer terhubung. Peer lain harus mendial endpoint control peer ini."
        } else {
            "Belum ada node terhubung. Node harus mendial endpoint control client ini."
        };
        frame.render_widget(Paragraph::new(empty).style(muted()).block(block), area);
        return;
    }
    let (id_column, addr_column) = if app.peer {
        ("PEER", "ADDR")
    } else {
        ("NODE", "PEER")
    };
    let header = Row::new(vec!["STATUS", "ON", id_column, addr_column])
        .style(muted().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snapshot
        .nodes
        .iter()
        .map(|node| {
            let name = if node.name == node.node_id {
                node.node_id.clone()
            } else {
                format!("{} ({})", node.name, node.node_id)
            };
            Row::new(vec![
                Cell::from(node.status.clone()).style(status_style(&node.status)),
                Cell::from(if node.enabled { "on" } else { "off" }).style(yes_style(node.enabled)),
                Cell::from(name),
                Cell::from(node.peer.clone()).style(muted()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(9),
        Constraint::Length(3),
        Constraint::Min(12),
        Constraint::Min(12),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(highlight_style(focused));
    let mut state = TableState::default();
    state.select(Some(app.client_node_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_ports(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let focused = app.client_panel == ClientPanel::Ports;
    let selected_node = snapshot.nodes.get(app.client_node_sel);
    let title = selected_node
        .map(|node| format!(" Port {} ({}) ", node.node_id, node.ports.len()))
        .unwrap_or_else(|| " Port ".into());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(title);
    let Some(node) = selected_node else {
        let text = if app.peer {
            "Pilih peer untuk melihat port-nya."
        } else {
            "Pilih node untuk melihat port-nya."
        };
        frame.render_widget(Paragraph::new(text).style(muted()).block(block), area);
        return;
    };
    if node.ports.is_empty() {
        let text = if app.peer {
            "Peer ini belum melaporkan port USB."
        } else {
            "Node ini belum melaporkan port USB."
        };
        frame.render_widget(Paragraph::new(text).style(muted()).block(block), area);
        return;
    }
    let header = Row::new(vec![
        "ON", "BUSID", "PRS", "EXP", "VID:PID", "VHCI", "ATTACH", "PRODUCT",
    ])
    .style(muted().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = node
        .ports
        .iter()
        .map(|port| {
            let device = port.port.device.as_ref();
            let (vhci, attach, attach_style) = match &port.attachment {
                Some(attachment) => (
                    attachment.vhci_port.to_string(),
                    attachment.status.clone(),
                    status_style(&attachment.status),
                ),
                None if port.port.in_use => ("-".into(), "busy".into(), status_style("busy")),
                None => ("-".into(), "-".into(), muted()),
            };
            let product = device
                .and_then(|dev| dev.product.clone())
                .unwrap_or_else(|| {
                    if port.port.is_hub {
                        "(hub)".into()
                    } else {
                        "-".into()
                    }
                });
            Row::new(vec![
                Cell::from(if port.client_enabled { "on" } else { "off" })
                    .style(yes_style(port.client_enabled)),
                Cell::from(port.port.busid.clone()).style(if port.port.error.is_some() {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                }),
                Cell::from(if port.port.present { "yes" } else { "-" })
                    .style(yes_style(port.port.present)),
                Cell::from(if port.port.exported { "yes" } else { "-" })
                    .style(yes_style(port.port.exported)),
                Cell::from(
                    device
                        .map(|dev| dev.vid_pid.clone())
                        .unwrap_or_else(|| "-".into()),
                ),
                Cell::from(vhci),
                Cell::from(attach).style(attach_style),
                Cell::from(product),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(3),
        Constraint::Length(8),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(9),
        Constraint::Length(4),
        Constraint::Length(8),
        Constraint::Min(8),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(highlight_style(focused));
    let mut state = TableState::default();
    state.select(Some(app.client_port_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_detail(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let Some(node) = snapshot.nodes.get(app.client_node_sel) else {
        return;
    };
    let mut spans = vec![Span::styled(
        format!(" {} ", node.node_id),
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(port) = node.ports.get(app.client_port_sel) {
        spans.push(Span::raw(format!(" {}", port.port.busid)));
        if let Some(device) = &port.port.device {
            spans.push(Span::raw(format!(
                " {} {}",
                device.vid_pid,
                device.product.as_deref().unwrap_or("")
            )));
        }
        if let Some(attachment) = &port.attachment {
            let mut text = format!(
                "  vhci={} status={}",
                attachment.vhci_port, attachment.status
            );
            if !attachment.vid_pid.is_empty() {
                text.push_str(&format!(" vid_pid={}", attachment.vid_pid));
            }
            spans.push(Span::styled(text, status_style(&attachment.status)));
            if let Some(error) = &attachment.error {
                spans.push(Span::styled(
                    format!("  error: {error}"),
                    Style::default().fg(Color::Red),
                ));
            }
        }
        if let Some(error) = &port.port.error {
            spans.push(Span::styled(
                format!("  error: {error}"),
                Style::default().fg(Color::Red),
            ));
        }
    } else {
        spans.push(Span::raw(format!(
            " {}  peer={}  terakhir={}s",
            node.name, node.peer, node.last_seen_secs
        )));
        if !node.connected {
            spans.push(Span::styled(" (terputus)", Style::default().fg(Color::Red)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_settings_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(2),
        Constraint::Length(2),
    ])
    .split(area);
    let service = app.service_status.as_deref().unwrap_or_else(|| {
        if is_service_config(&app.editor.path) {
            "daemon: memeriksa..."
        } else {
            "daemon: config kustom"
        }
    });
    render_summary_line(
        frame,
        chunks[0],
        format!(
            "pengaturan  {}  [{}]  {}",
            app.editor.path.display(),
            app.editor.status(),
            service
        ),
        app.editor.warning.as_deref(),
    );
    render_config_fields(frame, chunks[1], app);
    render_settings_actions(frame, chunks[2], app);
    render_footer(frame, chunks[3], app);
}

fn render_settings_actions(frame: &mut Frame, area: Rect, app: &App) {
    let key_style = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let key = |label: &'static str| Span::styled(label, key_style);
    let label = |text: &'static str| Span::styled(text, muted());
    let lines = vec![
        Line::from(vec![
            Span::raw(" "),
            key("[s]"),
            label(" simpan & jalankan  "),
            key("[p]"),
            label(" start/restart daemon  "),
            key("[x]"),
            label(" stop daemon"),
        ]),
        Line::from(vec![
            Span::raw(" "),
            key("[g]"),
            label(" generate token file  "),
            key("[c]"),
            label(" copy token  "),
            Span::styled(
                if app.editor.draft.auth.token_file.is_some() {
                    "mode: token file"
                } else if app.editor.draft.auth.token.is_some() {
                    "mode: token inline"
                } else {
                    "token belum diset"
                },
                muted(),
            ),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_config_fields(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(true))
        .title(" Semua pengaturan peer — Enter/Space ubah, s simpan & jalankan ");
    let header = Row::new(vec!["SETELAN", "NILAI"]).style(muted().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = CONFIG_FIELDS
        .iter()
        .map(|field| {
            let value = field.display(&app.editor.draft);
            let value_style = if field.is_bool() {
                yes_style(value == "on")
            } else if value == "(tidak diset)" || value == "(tidak ada)" {
                muted()
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(field.label()),
                Cell::from(value).style(value_style),
            ])
        })
        .collect();
    let table = Table::new(rows, [Constraint::Length(28), Constraint::Min(20)])
        .header(header)
        .block(block)
        .column_spacing(2)
        .row_highlight_style(highlight_style(true));
    let mut state = TableState::default();
    state.select(Some(app.editor.selection));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_unavailable(frame: &mut Frame, area: Rect, role: &str, url: &str, error: Option<&str>) {
    let mut lines = vec![
        Line::from(Span::styled(
            format!("{role} daemon tidak dapat dihubungi"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            url.to_string(),
            Style::default().fg(Color::Cyan),
        )),
    ];
    if let Some(err) = error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            err.to_string(),
            Style::default().fg(Color::Red),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Pastikan daemon berjalan dan URL dashboard benar.",
        muted(),
    )));
    lines.push(Line::from(Span::styled(
        "Tekan r untuk mencoba lagi.",
        muted(),
    )));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Red))
        .title(format!(" {role} "));
    let paragraph = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, area);
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(area);
    let hints = match (app.screen, app.node_panel, app.client_panel) {
        (Screen::Node, NodePanel::Ports, _) => {
            "q keluar · ↑↓ pilih · Space on/off · Tab panel · 1/2 layar · r segar · ? bantuan"
        }
        (Screen::Node, NodePanel::Clients, _) => {
            "q keluar · ↑↓ pilih · a tambah · d hapus · Tab panel · 1/2 · r segar · ? bantuan"
        }
        (Screen::Client, _, ClientPanel::Nodes) => {
            "↑↓ pilih · a setujui · x tolak · Spc/e on/off · d detach · Tab panel · ? · q keluar"
        }
        (Screen::Client, _, ClientPanel::Ports) => {
            "↑↓ pilih · Space attach on/off · Tab panel · t auto-approve · ? · q keluar"
        }
        (Screen::Settings, _, _) => {
            "↑↓ pilih · Enter/Space ubah · 1/2/3 layar · r segar · ? bantuan · q keluar"
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hints, muted()))),
        chunks[0],
    );
    let message = match app.active_flash() {
        Some(flash) => {
            let (marker, style) = if flash.error {
                ("✗", Style::default().fg(Color::Red))
            } else {
                ("✓", Style::default().fg(Color::Green))
            };
            Line::from(Span::styled(format!(" {marker} {}", flash.text), style))
        }
        None => Line::from(""),
    };
    frame.render_widget(Paragraph::new(message), chunks[1]);
}

fn render_help(frame: &mut Frame, area: Rect, peer: bool) {
    let send = if peer { "Kirim" } else { "Node" };
    let receive = if peer { "Terima" } else { "Client" };
    let target = if peer { "Peer tujuan" } else { "Client" };
    let remote = if peer { "peer" } else { "node" };
    let width = area.width.saturating_sub(4).clamp(40, 86);
    let height = area.height.saturating_sub(2).clamp(10, 32);
    let rect = centered_rect(area, width, height);
    let lines = vec![
        Line::from(Span::styled(
            "Global",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from("  q / Ctrl-C keluar · 1 / 2 / 3 pindah layar · ? bantuan"),
        Line::from("  r segarkan sekarang · t toggle auto-approve peer"),
        Line::from(""),
        Line::from(Span::styled(
            format!("Layar {send}"),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from("  Port: Space / Enter       aktif/nonaktifkan ekspor port"),
        Line::from(format!("  {target}: a tambah · d / Delete hapus endpoint")),
        Line::from(""),
        Line::from(Span::styled(
            format!("Layar {receive}"),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(format!(
            "  {remote}: a / x setujui / tolak · Space / e on / off"
        )),
        Line::from(format!("  {remote}: d detach semua device milik {remote}")),
        Line::from("  Port: Space / Enter       aktif/nonaktifkan auto-attach port"),
        Line::from(""),
        Line::from(Span::styled(
            "Layar Pengaturan",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from("  ↑↓ / Tab pindah setelan · Enter / Space ubah atau toggle"),
        Line::from("  s simpan & jalankan · p start/restart · x stop daemon"),
        Line::from("  g generate token file (konfirmasi) · c salin token (OSC 52)"),
    ];
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Bantuan — tekan tombol apa saja untuk menutup ");
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, rect);
}

fn render_input(frame: &mut Frame, area: Rect, input: &InputState) {
    let width = area.width.saturating_sub(4).clamp(32, 76);
    let rect = centered_rect(area, width, 4);
    frame.render_widget(Clear, rect);
    let title = match input.target {
        InputTarget::AddPeer => " Tambah peer tujuan ",
        InputTarget::Config(_) => " Ubah setelan ",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(title);
    let shown = if input.secret {
        "•".repeat(input.value.chars().count())
    } else {
        input.value.clone()
    };
    let lines = vec![
        Line::from(Span::styled(input.prompt.as_str(), muted())),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(shown),
            Span::styled("█", Style::default().fg(Color::Cyan)),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{self, Request, Response};
    use std::sync::Mutex;

    #[test]
    fn parses_url_variants() {
        let endpoint = HttpEndpoint::parse("127.0.0.1:8080").unwrap();
        assert_eq!(endpoint.url, "http://127.0.0.1:8080");
        assert_eq!(endpoint.host, "127.0.0.1");
        assert_eq!(endpoint.port, 8080);
        assert_eq!(endpoint.base_path, "");

        let endpoint = HttpEndpoint::parse("http://[::1]:8081/prefix/").unwrap();
        assert_eq!(endpoint.url, "http://[::1]:8081/prefix");
        assert_eq!(endpoint.host, "::1");
        assert_eq!(endpoint.port, 8081);
        assert_eq!(endpoint.base_path, "/prefix");

        let endpoint = HttpEndpoint::parse("http://example.test").unwrap();
        assert_eq!(endpoint.port, 80);

        assert!(HttpEndpoint::parse("https://example.test").is_err());
        assert!(HttpEndpoint::parse("http://[::1").is_err());
        assert!(HttpEndpoint::parse("http://host:0").is_err());
    }

    #[test]
    fn peer_base_url_maps_to_send_and_receive_roles() {
        let (send, receive) = peer_role_urls("http://127.0.0.1:8080/");
        assert_eq!(send, "http://127.0.0.1:8080/send");
        assert_eq!(receive, "http://127.0.0.1:8080/receive");
        let send_endpoint = HttpEndpoint::parse(&send).unwrap();
        let receive_endpoint = HttpEndpoint::parse(&receive).unwrap();
        assert_eq!(send_endpoint.base_path, "/send");
        assert_eq!(receive_endpoint.base_path, "/receive");
    }

    #[test]
    fn listen_address_becomes_local_url() {
        assert_eq!(url_from_listen("0.0.0.0:8080"), "http://127.0.0.1:8080");
        assert_eq!(url_from_listen("[::]:8081"), "http://[::1]:8081");
        assert_eq!(url_from_listen("127.0.0.1:9000"), "http://127.0.0.1:9000");
        assert_eq!(url_from_listen("localhost:9000"), "http://localhost:9000");
    }

    #[test]
    fn reads_web_listen_from_config_without_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        fs::write(&path, "web_listen = \"0.0.0.0:9123\"\nauth = {}\n").unwrap();
        assert_eq!(
            web_url_from_config(&path, "http://fallback").unwrap(),
            "http://127.0.0.1:9123"
        );
        assert_eq!(
            web_url_from_config(&dir.path().join("missing.toml"), "http://fallback").unwrap(),
            "http://fallback"
        );
    }

    #[test]
    fn parses_dashboard_state() {
        let node: NodeSnapshot = serde_json::from_str(
            r#"{
                "node": {
                    "node_id": "rumah",
                    "name": "Laptop Rumah",
                    "version": "0.1.0",
                    "usbip_listen": "10.8.0.1:3240",
                    "advertise": null
                },
                "ports": [{
                    "busid": "1-2",
                    "enabled": true,
                    "present": true,
                    "exported": true,
                    "in_use": false,
                    "is_hub": false,
                    "device": {
                        "busid": "1-2",
                        "vid": 1209,
                        "pid": 2211,
                        "vid_pid": "1209:8a33",
                        "product": "Test Device",
                        "manufacturer": null,
                        "serial": null,
                        "speed": "high",
                        "busnum": 1,
                        "devnum": 3,
                        "interfaces": 1,
                        "is_hub": false
                    },
                    "error": null,
                    "updated_at": 1
                }],
                "clients": [{
                    "endpoint": "10.8.0.2:3241",
                    "status": "approved",
                    "message": null,
                    "connected": true
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(node.node.node_id, "rumah");
        assert_eq!(node.ports[0].busid, "1-2");
        assert_eq!(node.clients[0].status, "approved");

        let client: ClientSnapshot = serde_json::from_str(
            r#"{
                "auto_approve": true,
                "nodes": [{
                    "node_id": "rumah",
                    "name": "Laptop Rumah",
                    "version": "0.1.0",
                    "peer": "10.8.0.1:54321",
                    "connected": true,
                    "status": "approved",
                    "enabled": true,
                    "last_seen_secs": 0,
                    "ports": [{
                        "busid": "1-2",
                        "enabled": true,
                        "present": true,
                        "exported": true,
                        "in_use": false,
                        "is_hub": false,
                        "device": null,
                        "error": null,
                        "updated_at": 1,
                        "client_enabled": true,
                        "attachment": {
                            "vhci_port": 3,
                            "status": "attached",
                            "error": null,
                            "device_key": "1-2:1209:8a33:3:1:high",
                            "vid_pid": "1209:8a33"
                        }
                    }]
                }]
            }"#,
        )
        .unwrap();
        assert!(client.auto_approve);
        assert_eq!(client.nodes[0].ports[0].port.busid, "1-2");
        assert_eq!(
            client.nodes[0].ports[0]
                .attachment
                .as_ref()
                .unwrap()
                .vhci_port,
            3
        );
    }

    #[test]
    fn config_editor_starts_and_saves_all_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc").join("peer.toml");
        let editor = ConfigEditor::load(path.clone());
        assert!(!editor.exists);
        assert_eq!(editor.status(), "belum ada file");
        let send = HttpEndpoint::parse("http://127.0.0.1:8080/send").unwrap();
        let receive = HttpEndpoint::parse("http://127.0.0.1:8080/receive").unwrap();
        let app = App::new(send, receive, editor);
        assert!(matches!(app.screen, Screen::Settings));

        let token_path = dir.path().join("token");
        fs::write(&token_path, "0123456789abcdef0123456789abcdef\n").unwrap();
        let mut editor = ConfigEditor::load(path.clone());
        ConfigField::PeerId
            .apply(&mut editor.draft, "rumah")
            .unwrap();
        ConfigField::Name
            .apply(&mut editor.draft, "Laptop Rumah")
            .unwrap();
        ConfigField::UsbipListen
            .apply(&mut editor.draft, "10.8.0.1:3240")
            .unwrap();
        ConfigField::Advertise
            .apply(&mut editor.draft, "10.8.0.1:3240")
            .unwrap();
        ConfigField::ControlListen
            .apply(&mut editor.draft, "10.8.0.1:3241")
            .unwrap();
        ConfigField::Peers
            .apply(&mut editor.draft, "10.8.0.2:3241, 10.8.0.3:3241")
            .unwrap();
        ConfigField::WebListen
            .apply(&mut editor.draft, "127.0.0.1:8080")
            .unwrap();
        ConfigField::StateDir
            .apply(
                &mut editor.draft,
                &dir.path().join("state").display().to_string(),
            )
            .unwrap();
        assert!(ConfigField::AutoApprove.toggle(&mut editor.draft));
        assert!(ConfigField::AutoAttach.toggle(&mut editor.draft));
        assert!(ConfigField::Modprobe.toggle(&mut editor.draft));
        ConfigField::OfflineGrace
            .apply(&mut editor.draft, "9")
            .unwrap();
        ConfigField::RetryMs
            .apply(&mut editor.draft, "250")
            .unwrap();
        ConfigField::HandshakeTimeout
            .apply(&mut editor.draft, "7")
            .unwrap();
        ConfigField::MaxSessions
            .apply(&mut editor.draft, "8")
            .unwrap();
        ConfigField::SessionPoll
            .apply(&mut editor.draft, "3")
            .unwrap();
        ConfigField::LogLevel
            .apply(&mut editor.draft, "debug")
            .unwrap();
        ConfigField::AuthTokenFile
            .apply(&mut editor.draft, &token_path.display().to_string())
            .unwrap();
        ConfigField::AuthMinLen
            .apply(&mut editor.draft, "24")
            .unwrap();
        assert!(ConfigField::AuthRequired.toggle(&mut editor.draft));
        assert!(ConfigField::AuthRequired.toggle(&mut editor.draft));
        editor.dirty = true;
        editor.save().unwrap();
        assert!(editor.exists);
        assert!(!editor.dirty);
        assert_eq!(editor.status(), "tersimpan");

        let loaded = PeerConfig::load(&path).unwrap();
        assert_eq!(loaded.peer_id(), "rumah");
        assert_eq!(loaded.name(), "Laptop Rumah");
        assert_eq!(loaded.usbip_listen, "10.8.0.1:3240");
        assert_eq!(loaded.advertise.as_deref(), Some("10.8.0.1:3240"));
        assert_eq!(loaded.control_listen, "10.8.0.1:3241");
        assert_eq!(loaded.peers, ["10.8.0.2:3241", "10.8.0.3:3241"]);
        assert_eq!(loaded.web_listen, "127.0.0.1:8080");
        assert_eq!(loaded.state_dir, dir.path().join("state"));
        assert!(!loaded.auto_approve);
        assert!(!loaded.auto_attach);
        assert_eq!(loaded.offline_grace_secs, 9);
        assert_eq!(loaded.retry_ms, 250);
        assert_eq!(loaded.handshake_timeout_secs, 7);
        assert_eq!(loaded.max_sessions, 8);
        assert_eq!(loaded.session_poll_secs, 3);
        assert!(!loaded.modprobe);
        assert_eq!(loaded.log_level.as_deref(), Some("debug"));
        assert_eq!(
            loaded.auth.token_file.as_deref(),
            Some(token_path.as_path())
        );
        assert_eq!(loaded.auth.min_token_len, 24);
    }

    #[test]
    fn only_default_config_path_is_managed_by_systemd_service() {
        assert!(is_service_config(Path::new(SERVICE_CONFIG_PATH)));
        assert!(!is_service_config(Path::new("/tmp/peer.toml")));
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("peer.toml");
        fs::write(&custom, "peer_id = \"x\"\n").unwrap();
        let result = apply_saved_config(&custom).unwrap();
        assert!(result.contains("config kustom"));
    }

    #[test]
    fn config_editor_refuses_to_overwrite_unreadable_config_without_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.toml");
        fs::write(&path, "not = [valid toml\n").unwrap();
        let mut editor = ConfigEditor::load(path.clone());
        assert!(editor.exists);
        assert!(editor.load_failed);
        assert_eq!(editor.status(), "gagal dibaca");
        let err = editor.save().unwrap_err();
        assert!(err.contains("tekan s sekali lagi"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "not = [valid toml\n");
        editor.save().unwrap();
        assert!(!editor.load_failed);
        assert!(PeerConfig::load_unchecked(&path).is_ok());
    }

    #[test]
    fn config_fields_reject_invalid_values_and_handle_secrets() {
        let mut cfg = PeerConfig::default();
        assert!(ConfigField::UsbipListen
            .apply(&mut cfg, "not-an-address")
            .is_err());
        assert!(ConfigField::Peers
            .apply(&mut cfg, "10.8.0.1:3241, bad:port")
            .is_err());
        assert!(ConfigField::RetryMs.apply(&mut cfg, "0").is_err());
        assert!(ConfigField::LogLevel.apply(&mut cfg, "verbose").is_err());
        assert!(
            ConfigField::AuthToken.apply(&mut cfg, "too-short").is_err()
                || cfg.validate_structure().is_err()
        );
        assert!(ConfigField::AuthMinLen.apply(&mut cfg, "8").is_err());

        ConfigField::AuthTokenFile
            .apply(&mut cfg, "/etc/usbflow/token")
            .unwrap();
        assert!(cfg.auth.token_file.is_some());
        ConfigField::AuthToken
            .apply(&mut cfg, "0123456789abcdef0123456789abcdef")
            .unwrap();
        assert!(cfg.auth.token_file.is_none());
        assert!(cfg.auth.token.is_some());
        assert_eq!(ConfigField::AuthToken.display(&cfg), "••••••••");
        ConfigField::AuthTokenFile
            .apply(&mut cfg, "/etc/usbflow/token")
            .unwrap();
        assert!(cfg.auth.token.is_none());
        assert!(cfg.auth.token_file.is_some());
    }

    #[test]
    fn base64_and_osc52_clipboard_sequence() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(
            base64_encode(b"0123456789abcdef"),
            "MDEyMzQ1Njc4OWFiY2RlZg=="
        );
        assert_eq!(
            osc52_sequence("0123456789abcdef"),
            b"\x1b]52;c;MDEyMzQ1Njc4OWFiY2RlZg==\x07"
        );
    }

    #[test]
    fn generates_random_hex_tokens_with_requested_length() {
        let token = generate_random_token(DEFAULT_MIN_TOKEN_LEN).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let longer = generate_random_token(100).unwrap();
        assert!(longer.len() >= 100);
        assert_eq!(longer.len() % 2, 0);
        assert_ne!(token, generate_random_token(DEFAULT_MIN_TOKEN_LEN).unwrap());
        assert!(generate_random_token(crate::auth::MAX_TOKEN_LEN + 1).is_err());
    }

    #[test]
    fn generates_token_file_atomically_with_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("token");
        let config_path = dir.path().join("peer.toml");
        let message = generate_token_file(&path, &config_path, 24).unwrap();
        assert!(message.contains("mode 0600"));
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.trim().len() >= 64);

        let auth = AuthConfig {
            required: true,
            token_file: Some(path.clone()),
            ..AuthConfig::default()
        };
        let resolved = auth.resolved_token().unwrap().unwrap();
        assert_eq!(resolved, raw.trim());
        // Replacing an existing file works without changing its permissions.
        generate_token_file(&path, &config_path, 24).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_ne!(fs::read_to_string(&path).unwrap(), raw);

        assert!(generate_token_file(&path, &path, 24).is_err());
        let directory = dir.path().join("dir-target");
        fs::create_dir(&directory).unwrap();
        let err = generate_token_file(&directory, &config_path, 24).unwrap_err();
        assert!(err.contains("bukan file biasa"));
        assert!(directory.is_dir());
    }

    #[test]
    fn token_generate_key_requires_overwrite_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.toml");
        let editor = ConfigEditor::load(path);
        let send = HttpEndpoint::parse("http://127.0.0.1:8080/send").unwrap();
        let receive = HttpEndpoint::parse("http://127.0.0.1:8080/receive").unwrap();
        let mut app = App::new(send, receive, editor);
        assert!(matches!(app.screen, Screen::Settings));
        let token_path = dir.path().join("token");
        fs::write(&token_path, "0123456789abcdef0123456789abcdef\n").unwrap();
        app.editor.draft.auth.token_file = Some(token_path.clone());
        app.editor.draft.auth.token = None;

        let (tx, rx) = mpsc::channel();
        let force = AtomicBool::new(false);
        let key = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        assert!(!app.handle_key(key, &tx, &force, &force));
        assert_eq!(
            app.confirm_token_overwrite.as_deref(),
            Some(token_path.as_path())
        );
        assert!(rx.try_recv().is_err());

        assert!(!app.handle_key(key, &tx, &force, &force));
        assert!(app.confirm_token_overwrite.is_none());
        match rx.try_recv().unwrap() {
            ActionJob::GenerateToken {
                path,
                config_path,
                min_len,
            } => {
                assert_eq!(path, token_path);
                assert_eq!(config_path, app.editor.path);
                assert_eq!(min_len, app.editor.draft.auth.min_token_len);
            }
            _ => panic!("expected GenerateToken job"),
        }
    }

    #[test]
    fn http_get_and_post_roundtrip() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let handler = {
            let seen = Arc::clone(&seen);
            Arc::new(
                move |req: &Request| match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/api/state") => Response::json(&serde_json::json!({
                        "node": {
                            "node_id": "test",
                            "name": "Test",
                            "version": "0.1.0",
                            "usbip_listen": "127.0.0.1:3240",
                            "advertise": null
                        },
                        "ports": [],
                        "clients": []
                    })),
                    ("POST", "/api/ports") => {
                        let body: serde_json::Value = req.json().unwrap();
                        seen.lock().unwrap().push(body.to_string());
                        Response::json(&serde_json::json!({ "ok": true }))
                    }
                    _ => Response::error(404, "not found"),
                },
            )
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let addr = web::serve("127.0.0.1:0", handler, Arc::clone(&shutdown)).unwrap();
        let endpoint = HttpEndpoint::parse(&format!("http://{addr}")).unwrap();
        let snapshot: NodeSnapshot = endpoint.get_json("/api/state").unwrap();
        assert_eq!(snapshot.node.node_id, "test");
        endpoint
            .post_json(
                "/api/ports",
                &serde_json::json!({ "busid": "1-2", "enabled": true }),
            )
            .unwrap();
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["{\"busid\":\"1-2\",\"enabled\":true}"]
        );
        assert!(endpoint
            .post_json("/api/missing", &serde_json::json!({}))
            .is_err());
        shutdown.store(true, Ordering::Relaxed);
    }
}
