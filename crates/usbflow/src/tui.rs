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
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Padding, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::{Frame, Terminal};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::client::Endpoint;
use crate::config::parse_toml;
use crate::control::PortState;
use crate::peer_config::PeerConfig;
use crate::usbguard::PARAMETERS;

const POLL_TIMEOUT: Duration = Duration::from_millis(1500);
const POST_TIMEOUT: Duration = Duration::from_secs(5);
const FLASH_SECS: u64 = 8;
const SERVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);

const BG: Color = Color::Rgb(12, 16, 23);
const BORDER: Color = Color::Rgb(45, 58, 78);
const TEXT: Color = Color::Rgb(226, 232, 240);
const MUTED: Color = Color::Rgb(100, 116, 139);
const DIM: Color = Color::Rgb(64, 78, 99);
const ACCENT: Color = Color::Rgb(56, 189, 248);
const GREEN: Color = Color::Rgb(52, 211, 153);
const YELLOW: Color = Color::Rgb(250, 204, 21);
const RED: Color = Color::Rgb(248, 113, 113);
const SELECTED_BG: Color = Color::Rgb(30, 41, 59);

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

/// Convert a configured `listen` address into a browsable URL.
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

/// Read only `listen` from the peer config so the TUI can derive the
/// dashboard URL even when the file is not fully valid yet.
pub fn web_url_from_config(path: &Path, default_url: &str) -> Result<String> {
    if !path.exists() {
        return Ok(default_url.to_string());
    }
    #[derive(Deserialize, Default)]
    struct ListenOnly {
        #[serde(default)]
        listen: Option<String>,
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let parsed: ListenOnly = parse_toml(&raw, path)?;
    Ok(parsed
        .listen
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
    listen: String,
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

#[derive(Debug, Clone, Deserialize)]
struct UsbguardSnapshot {
    available: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    auto_authorize: bool,
    #[serde(default)]
    devices: Vec<UsbguardRule>,
    #[serde(default)]
    rules: Vec<UsbguardRule>,
    #[serde(default)]
    parameters: Vec<UsbguardParameter>,
}

#[derive(Debug, Clone, Deserialize)]
struct UsbguardRule {
    id: u32,
    #[serde(default)]
    target: String,
    #[serde(default)]
    rule: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default)]
    vid_pid: Option<String>,
    #[serde(default)]
    via_port: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct UsbguardParameter {
    name: String,
    value: String,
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
    Usbguard(Result<UsbguardSnapshot, String>),
    Action(Result<String, String>),
    Service(Result<SystemStatus, String>),
}

struct ActionRequest {
    endpoint: HttpEndpoint,
    path: &'static str,
    body: serde_json::Value,
    error_label: String,
    success: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitKind {
    Daemon,
    Usbguard,
}

impl UnitKind {
    fn unit(self) -> &'static str {
        match self {
            Self::Daemon => DAEMON_SERVICE,
            Self::Usbguard => USBGUARD_SERVICE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Daemon => "usbflow-peer",
            Self::Usbguard => "usbguard",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitOp {
    ToggleActive,
    ToggleEnabled,
    Restart,
}

enum ActionJob {
    Http(ActionRequest),
    ApplyConfig {
        path: PathBuf,
    },
    Unit {
        path: PathBuf,
        kind: UnitKind,
        op: UnitOp,
    },
    ServiceStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UnitStatus {
    active: String,
    enabled: String,
}

impl UnitStatus {
    fn unknown() -> Self {
        Self {
            active: "unknown".into(),
            enabled: "unknown".into(),
        }
    }

    fn installed(&self) -> bool {
        self.active != "unknown" && self.enabled != "not-found"
    }

    fn is_active(&self) -> bool {
        matches!(self.active.as_str(), "active" | "reloading")
    }

    fn is_enabled(&self) -> bool {
        matches!(self.enabled.as_str(), "enabled" | "enabled-runtime")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SystemStatus {
    service: UnitStatus,
    usbguard: UnitStatus,
}

const DAEMON_SERVICE: &str = "usbflow-peer.service";
const USBGUARD_SERVICE: &str = "usbguard.service";
const SERVICE_CONFIG_PATH: &str = "/etc/usbflow/peer.toml";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Node,
    Client,
    System,
    Usbguard,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardPanel {
    Devices,
    Rules,
    Parameters,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemFocus {
    Service,
    Usbguard,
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
    Listen,
    Advertise,
    Peers,
    StateDir,
    AutoApprove,
    AutoAttach,
    OfflineGrace,
    RetryMs,
    HandshakeTimeout,
    MaxSessions,
    SessionPoll,
    Modprobe,
    AutoAuthorize,
    LogLevel,
}

const CONFIG_FIELDS: [ConfigField; 16] = [
    ConfigField::PeerId,
    ConfigField::Name,
    ConfigField::Listen,
    ConfigField::Advertise,
    ConfigField::Peers,
    ConfigField::StateDir,
    ConfigField::AutoApprove,
    ConfigField::AutoAttach,
    ConfigField::OfflineGrace,
    ConfigField::RetryMs,
    ConfigField::HandshakeTimeout,
    ConfigField::MaxSessions,
    ConfigField::SessionPoll,
    ConfigField::Modprobe,
    ConfigField::AutoAuthorize,
    ConfigField::LogLevel,
];

impl ConfigField {
    fn label(self) -> &'static str {
        match self {
            Self::PeerId => "Peer ID",
            Self::Name => "Nama",
            Self::Listen => "Listen (satu port)",
            Self::Advertise => "Advertise",
            Self::Peers => "Peer tujuan",
            Self::StateDir => "State dir",
            Self::AutoApprove => "Auto-approve",
            Self::AutoAttach => "Auto-attach",
            Self::OfflineGrace => "Offline grace (s)",
            Self::RetryMs => "Retry (ms)",
            Self::HandshakeTimeout => "Handshake timeout (s)",
            Self::MaxSessions => "Max sessions",
            Self::SessionPoll => "Poll sesi (s)",
            Self::Modprobe => "Modprobe",
            Self::AutoAuthorize => "Auto-authorize (USBGuard)",
            Self::LogLevel => "Log level",
        }
    }

    fn is_bool(self) -> bool {
        matches!(
            self,
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AutoAuthorize
        )
    }

    fn prompt(self) -> String {
        let suffix = match self {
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
            Self::Listen => cfg.listen.clone(),
            Self::Advertise => cfg
                .advertise
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "(otomatis)".into()),
            Self::Peers => {
                if cfg.peers.is_empty() {
                    "(tidak ada)".into()
                } else {
                    cfg.peers.join(", ")
                }
            }
            Self::StateDir => cfg.state_dir.display().to_string(),
            Self::AutoApprove => on_off(cfg.auto_approve),
            Self::AutoAttach => on_off(cfg.auto_attach),
            Self::OfflineGrace => cfg.offline_grace_secs.to_string(),
            Self::RetryMs => cfg.retry_ms.to_string(),
            Self::HandshakeTimeout => cfg.handshake_timeout_secs.to_string(),
            Self::MaxSessions => cfg.max_sessions.to_string(),
            Self::SessionPoll => cfg.session_poll_secs.to_string(),
            Self::Modprobe => on_off(cfg.modprobe),
            Self::AutoAuthorize => on_off(cfg.auto_authorize),
            Self::LogLevel => cfg
                .log_level
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "info (default)".into()),
        }
    }

    fn edit_value(self, cfg: &PeerConfig) -> String {
        match self {
            Self::PeerId => cfg.peer_id.clone().unwrap_or_else(|| cfg.peer_id()),
            Self::Name => cfg.name.clone().unwrap_or_else(|| cfg.name()),
            Self::Listen => cfg.listen.clone(),
            Self::Advertise => cfg.advertise.clone().unwrap_or_default(),
            Self::Peers => cfg.peers.join(", "),
            Self::StateDir => cfg.state_dir.display().to_string(),
            Self::OfflineGrace => cfg.offline_grace_secs.to_string(),
            Self::RetryMs => cfg.retry_ms.to_string(),
            Self::HandshakeTimeout => cfg.handshake_timeout_secs.to_string(),
            Self::MaxSessions => cfg.max_sessions.to_string(),
            Self::SessionPoll => cfg.session_poll_secs.to_string(),
            Self::LogLevel => cfg.log_level.clone().unwrap_or_default(),
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AutoAuthorize => {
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
            Self::AutoAuthorize => {
                cfg.auto_authorize = !cfg.auto_authorize;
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
            Self::Listen => set_socket_addr(&mut cfg.listen, value, "Listen"),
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
            Self::AutoApprove | Self::AutoAttach | Self::Modprobe | Self::AutoAuthorize => {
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

fn next_parameter_value(name: &str, current: &str) -> Option<&'static str> {
    let (_, values) = PARAMETERS
        .iter()
        .find(|(candidate, _)| *candidate == name)?;
    if values.is_empty() {
        return None;
    }
    let index = values
        .iter()
        .position(|value| *value == current)
        .map(|index| index + 1)
        .unwrap_or(0)
        % values.len();
    Some(values[index])
}

fn set_socket_addr(slot: &mut String, value: &str, label: &str) -> Result<(), String> {
    value
        .parse::<SocketAddr>()
        .map_err(|_| format!("{label} harus berupa IP:port, mis. 10.8.0.1:3240"))?;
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
    UsbguardRule,
}

#[derive(Clone)]
struct InputState {
    prompt: String,
    value: String,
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
    editor: ConfigEditor,
    node: Remote<NodeSnapshot>,
    client: Remote<ClientSnapshot>,
    usbguard: Remote<UsbguardSnapshot>,
    screen: Screen,
    node_panel: NodePanel,
    client_panel: ClientPanel,
    system_focus: SystemFocus,
    node_port_sel: usize,
    node_client_sel: usize,
    client_node_sel: usize,
    client_port_sel: usize,
    guard_panel: GuardPanel,
    guard_device_sel: usize,
    guard_rule_sel: usize,
    guard_param_sel: usize,
    guard_permanent: bool,
    input: Option<InputState>,
    help: bool,
    flash: Option<Flash>,
    system_status: Option<SystemStatus>,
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
            editor,
            node: Remote::default(),
            client: Remote::default(),
            usbguard: Remote::default(),
            screen: initial_screen,
            node_panel: NodePanel::Ports,
            client_panel: ClientPanel::Nodes,
            system_focus: SystemFocus::Service,
            node_port_sel: 0,
            node_client_sel: 0,
            client_node_sel: 0,
            client_port_sel: 0,
            guard_panel: GuardPanel::Devices,
            guard_device_sel: 0,
            guard_rule_sel: 0,
            guard_param_sel: 0,
            guard_permanent: false,
            input: None,
            help: false,
            flash: None,
            system_status: None,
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
            Event::Usbguard(Ok(snapshot)) => {
                self.usbguard.data = Some(snapshot);
                self.usbguard.error = None;
                self.clamp_selections();
            }
            Event::Usbguard(Err(err)) => self.usbguard.error = Some(err),
            Event::Action(Ok(message)) => self.set_flash(message, false),
            Event::Action(Err(message)) => self.set_flash(message, true),
            Event::Service(Ok(status)) => self.system_status = Some(status),
            Event::Service(Err(_)) => {
                self.system_status = Some(SystemStatus {
                    service: UnitStatus::unknown(),
                    usbguard: UnitStatus::unknown(),
                });
            }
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

        let (devices, rules, params) = self
            .usbguard
            .data
            .as_ref()
            .filter(|snapshot| snapshot.available)
            .map(|snapshot| {
                (
                    snapshot.devices.len(),
                    snapshot.rules.len(),
                    snapshot.parameters.len(),
                )
            })
            .unwrap_or((0, 0, 0));
        self.guard_device_sel = clamp_index(self.guard_device_sel, devices);
        self.guard_rule_sel = clamp_index(self.guard_rule_sel, rules);
        self.guard_param_sel = clamp_index(self.guard_param_sel, params);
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
        force_guard: &AtomicBool,
    ) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char('c') && ctrl {
            return true;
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
                        if input.value.len() < 4096 {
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
                self.screen = Screen::System;
                return false;
            }
            KeyCode::Char('4') => {
                self.screen = Screen::Settings;
                return false;
            }
            KeyCode::Char('5') => {
                self.screen = Screen::Usbguard;
                return false;
            }
            KeyCode::Char('s') => {
                self.save_config(action_tx);
                return false;
            }
            KeyCode::Char('r') => {
                force_node.store(true, Ordering::Relaxed);
                force_client.store(true, Ordering::Relaxed);
                force_guard.store(true, Ordering::Relaxed);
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
                    Screen::System => {
                        self.system_focus = match self.system_focus {
                            SystemFocus::Service => SystemFocus::Usbguard,
                            SystemFocus::Usbguard => SystemFocus::Service,
                        };
                    }
                    Screen::Usbguard => {
                        self.guard_panel = match self.guard_panel {
                            GuardPanel::Devices => GuardPanel::Rules,
                            GuardPanel::Rules => GuardPanel::Parameters,
                            GuardPanel::Parameters => GuardPanel::Devices,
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
            Screen::System => self.handle_system_key(code, action_tx),
            Screen::Usbguard => self.handle_guard_key(code, action_tx),
            Screen::Settings => self.handle_settings_key(code),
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
            InputTarget::UsbguardRule => {
                let rule = input.value.trim().to_string();
                if rule.is_empty() {
                    self.set_flash("aturan USBGuard tidak boleh kosong", true);
                    return;
                }
                let temporary = !self.guard_permanent;
                let request = ActionRequest {
                    endpoint: self.node_endpoint.clone(),
                    path: "/api/usbguard/rules",
                    body: serde_json::json!({
                        "action": "append",
                        "rule": rule,
                        "temporary": temporary,
                    }),
                    error_label: "tambah aturan USBGuard".into(),
                    success: format!(
                        "aturan USBGuard ditambahkan{}",
                        if temporary {
                            " (sementara)"
                        } else {
                            " (permanen)"
                        }
                    ),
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

    fn dispatch_unit(&mut self, action_tx: &Sender<ActionJob>, kind: UnitKind, op: UnitOp) {
        let path = self.editor.path.clone();
        if action_tx.send(ActionJob::Unit { path, kind, op }).is_err() {
            self.set_flash("worker aksi berhenti", true);
        }
    }

    fn handle_guard_key(&mut self, code: KeyCode, action_tx: &Sender<ActionJob>) {
        if code == KeyCode::Char('p') {
            self.guard_permanent = !self.guard_permanent;
            let mode = if self.guard_permanent {
                "permanen (menulis rules.conf)"
            } else {
                "sementara"
            };
            self.set_flash(format!("mode aksi USBGuard: {mode}"), false);
            return;
        }
        match self.guard_panel {
            GuardPanel::Devices => {
                let len = self
                    .usbguard
                    .data
                    .as_ref()
                    .filter(|snapshot| snapshot.available)
                    .map_or(0, |snapshot| snapshot.devices.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.guard_device_sel = move_selection(self.guard_device_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.guard_device_sel = move_selection(self.guard_device_sel, len, 1);
                    }
                    KeyCode::Home => self.guard_device_sel = 0,
                    KeyCode::End => self.guard_device_sel = len.saturating_sub(1),
                    KeyCode::Char('a') | KeyCode::Char('b') | KeyCode::Char('x') => {
                        let (target, label) = match code {
                            KeyCode::Char('a') => ("allow", "allow"),
                            KeyCode::Char('b') => ("block", "block"),
                            _ => ("reject", "reject"),
                        };
                        let Some(device) = self
                            .usbguard
                            .data
                            .as_ref()
                            .filter(|snapshot| snapshot.available)
                            .and_then(|snapshot| snapshot.devices.get(self.guard_device_sel))
                            .cloned()
                        else {
                            self.set_flash("tidak ada device USBGuard terpilih", true);
                            return;
                        };
                        let permanent = self.guard_permanent;
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/usbguard/devices",
                            body: serde_json::json!({
                                "id": device.id,
                                "target": target,
                                "permanent": permanent,
                            }),
                            error_label: format!("{label} device USBGuard #{}", device.id),
                            success: format!(
                                "device #{}: {label}{}",
                                device.id,
                                if permanent { " (permanen)" } else { "" }
                            ),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
            GuardPanel::Rules => {
                let len = self
                    .usbguard
                    .data
                    .as_ref()
                    .filter(|snapshot| snapshot.available)
                    .map_or(0, |snapshot| snapshot.rules.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.guard_rule_sel = move_selection(self.guard_rule_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.guard_rule_sel = move_selection(self.guard_rule_sel, len, 1);
                    }
                    KeyCode::Home => self.guard_rule_sel = 0,
                    KeyCode::End => self.guard_rule_sel = len.saturating_sub(1),
                    KeyCode::Char('a') => {
                        let mode = if self.guard_permanent {
                            "permanen"
                        } else {
                            "sementara"
                        };
                        self.input = Some(InputState {
                            prompt: format!("Aturan USBGuard ({mode}), mis. allow id 1234:5678"),
                            value: String::new(),
                            target: InputTarget::UsbguardRule,
                        });
                    }
                    KeyCode::Char('d') | KeyCode::Delete => {
                        let Some(rule) = self
                            .usbguard
                            .data
                            .as_ref()
                            .filter(|snapshot| snapshot.available)
                            .and_then(|snapshot| snapshot.rules.get(self.guard_rule_sel))
                            .cloned()
                        else {
                            self.set_flash("tidak ada aturan USBGuard terpilih", true);
                            return;
                        };
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/usbguard/rules",
                            body: serde_json::json!({
                                "action": "remove",
                                "id": rule.id,
                            }),
                            error_label: format!("hapus aturan USBGuard #{}", rule.id),
                            success: format!("aturan USBGuard #{} dihapus", rule.id),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
            GuardPanel::Parameters => {
                let len = self
                    .usbguard
                    .data
                    .as_ref()
                    .filter(|snapshot| snapshot.available)
                    .map_or(0, |snapshot| snapshot.parameters.len());
                match code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.guard_param_sel = move_selection(self.guard_param_sel, len, -1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.guard_param_sel = move_selection(self.guard_param_sel, len, 1);
                    }
                    KeyCode::Home => self.guard_param_sel = 0,
                    KeyCode::End => self.guard_param_sel = len.saturating_sub(1),
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        let Some(parameter) = self
                            .usbguard
                            .data
                            .as_ref()
                            .filter(|snapshot| snapshot.available)
                            .and_then(|snapshot| snapshot.parameters.get(self.guard_param_sel))
                            .cloned()
                        else {
                            self.set_flash("tidak ada parameter USBGuard terpilih", true);
                            return;
                        };
                        let Some(next) = next_parameter_value(&parameter.name, &parameter.value)
                        else {
                            self.set_flash("parameter USBGuard tidak dikenal", true);
                            return;
                        };
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/usbguard/parameters",
                            body: serde_json::json!({
                                "name": parameter.name,
                                "value": next,
                            }),
                            error_label: format!("ubah parameter {}", parameter.name),
                            success: format!("{}: {next}", parameter.name),
                        };
                        self.dispatch(action_tx, request);
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_system_key(&mut self, code: KeyCode, action_tx: &Sender<ActionJob>) {
        let kind = match self.system_focus {
            SystemFocus::Service => UnitKind::Daemon,
            SystemFocus::Usbguard => UnitKind::Usbguard,
        };
        match code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.system_focus = SystemFocus::Service;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.system_focus = SystemFocus::Usbguard;
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                self.dispatch_unit(action_tx, kind, UnitOp::ToggleActive);
            }
            KeyCode::Char('e') => {
                self.dispatch_unit(action_tx, kind, UnitOp::ToggleEnabled);
            }
            KeyCode::Char('p') => {
                self.dispatch_unit(action_tx, kind, UnitOp::Restart);
            }
            _ => {}
        }
    }

    fn handle_settings_key(&mut self, code: KeyCode) {
        let len = CONFIG_FIELDS.len();
        match code {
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
                        target: InputTarget::Config(field),
                    });
                }
            }
            _ => {}
        }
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
                        self.input = Some(InputState {
                            prompt: "Endpoint peer tujuan (host:port), mis. 10.8.0.2:3240".into(),
                            value: String::new(),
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
                            self.set_flash("tidak ada peer tujuan terpilih", true);
                            return;
                        };
                        let endpoint = client.endpoint.clone();
                        let request = ActionRequest {
                            endpoint: self.node_endpoint.clone(),
                            path: "/api/clients",
                            body: serde_json::json!({
                                "action": "remove",
                                "endpoint": endpoint,
                            }),
                            error_label: format!("hapus peer tujuan {endpoint}"),
                            success: format!("peer tujuan {endpoint} dihapus"),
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
                        self.node_action(action_tx, "approve", "peer disetujui");
                    }
                    KeyCode::Char('x') => {
                        self.node_action(action_tx, "reject", "peer ditolak");
                    }
                    KeyCode::Char(' ') | KeyCode::Char('e') => {
                        let Some(node) = self.selected_client_node() else {
                            self.set_flash("tidak ada peer terpilih", true);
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
                            self.set_flash("tidak ada peer terpilih", true);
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
            self.set_flash("tidak ada peer terpilih", true);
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
    path: &'static str,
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
                .get_json::<T>(path)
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
                    ActionJob::Unit { path, kind, op } => {
                        Event::Action(run_unit_action(&path, kind, op))
                    }
                    ActionJob::ServiceStatus => Event::Service(system_status()),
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
    // Validate fully before touching a running daemon, so a half-written
    // config cannot take down a healthy service.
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
    Ok(format!("daemon {DAEMON_SERVICE} dihentikan"))
}

fn unit_status(unit: &str) -> Result<UnitStatus, String> {
    Ok(UnitStatus {
        active: systemctl_word(&["is-active", unit])?,
        enabled: systemctl_word(&["is-enabled", unit])?,
    })
}

fn system_status() -> Result<SystemStatus, String> {
    let service = unit_status(DAEMON_SERVICE).unwrap_or_else(|_| UnitStatus::unknown());
    let usbguard = unit_status(USBGUARD_SERVICE).unwrap_or_else(|_| UnitStatus::unknown());
    Ok(SystemStatus { service, usbguard })
}

fn systemctl_checked(args: &[&str], label: &str) -> Result<(), String> {
    let output = systemctl_output(args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("{label}: {}", command_failure(&output)))
    }
}

fn toggle_unit_enabled(unit: &str, status: &UnitStatus, label: &str) -> Result<String, String> {
    let enable = !status.is_enabled();
    let action = if enable { "enable" } else { "disable" };
    systemctl_checked(&[action, unit], &format!("gagal {action} {label}"))?;
    Ok(format!("{label} {action}"))
}

fn run_unit_action(path: &Path, kind: UnitKind, op: UnitOp) -> Result<String, String> {
    if kind == UnitKind::Daemon && !is_service_config(path) {
        return Err(
            "kontrol usbflow-peer hanya untuk config default /etc/usbflow/peer.toml".into(),
        );
    }
    let status = unit_status(kind.unit())?;
    if status.active == "unknown" || !status.installed() {
        return Err(format!("{} belum terpasang", kind.unit()));
    }
    match (kind, op) {
        (UnitKind::Daemon, UnitOp::ToggleActive) => {
            if status.is_active() {
                stop_service_daemon(path)
            } else {
                start_service_daemon(path)
            }
        }
        (UnitKind::Daemon, UnitOp::ToggleEnabled) => {
            toggle_unit_enabled(kind.unit(), &status, kind.label())
        }
        (UnitKind::Daemon, UnitOp::Restart) => start_service_daemon(path),
        (UnitKind::Usbguard, UnitOp::ToggleActive) => {
            if status.is_active() {
                systemctl_checked(&["stop", USBGUARD_SERVICE], "gagal menghentikan usbguard")?;
                Ok("usbguard dihentikan".into())
            } else {
                systemctl_checked(&["start", USBGUARD_SERVICE], "gagal menjalankan usbguard")?;
                Ok("usbguard dijalankan".into())
            }
        }
        (UnitKind::Usbguard, UnitOp::ToggleEnabled) => {
            toggle_unit_enabled(kind.unit(), &status, kind.label())
        }
        (UnitKind::Usbguard, UnitOp::Restart) => {
            systemctl_checked(&["restart", USBGUARD_SERVICE], "gagal restart usbguard")?;
            Ok("usbguard dijalankan ulang".into())
        }
    }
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
    let force_guard = Arc::new(AtomicBool::new(false));

    spawn_poller(
        node_endpoint.clone(),
        "/api/state",
        event_tx.clone(),
        Arc::clone(&force_node),
        options.refresh,
        Event::Node,
    )?;
    spawn_poller(
        client_endpoint.clone(),
        "/api/state",
        event_tx.clone(),
        Arc::clone(&force_client),
        options.refresh,
        Event::Client,
    )?;
    spawn_poller(
        node_endpoint.clone(),
        "/api/usbguard",
        event_tx.clone(),
        Arc::clone(&force_guard),
        options.refresh,
        Event::Usbguard,
    )?;
    spawn_action_worker(action_rx, event_tx)?;

    let editor = ConfigEditor::load(options.config_path);
    let mut app = App::new(node_endpoint, client_endpoint, editor);
    if let Some(warning) = app.editor.warning.clone() {
        app.set_flash(warning, true);
    }
    let _ = action_tx.send(ActionJob::ServiceStatus);
    let mut last_service_poll = Instant::now();
    loop {
        while let Ok(event) = event_rx.try_recv() {
            let was_action = matches!(event, Event::Action(_));
            app.apply_event(event);
            if was_action {
                force_node.store(true, Ordering::Relaxed);
                force_client.store(true, Ordering::Relaxed);
                force_guard.store(true, Ordering::Relaxed);
                let _ = action_tx.send(ActionJob::ServiceStatus);
            }
        }
        if last_service_poll.elapsed() >= SERVICE_POLL_INTERVAL {
            let _ = action_tx.send(ActionJob::ServiceStatus);
            last_service_poll = Instant::now();
        }
        terminal.draw(|frame| draw(frame, &app))?;

        if event::poll(Duration::from_millis(100))? {
            if let CrosstermEvent::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press
                    && app.handle_key(key, &action_tx, &force_node, &force_client, &force_guard)
                {
                    break;
                }
            }
        }
    }
    drop(terminal);
    Ok(())
}

fn base() -> Style {
    Style::default().fg(TEXT).bg(BG)
}

fn muted() -> Style {
    Style::default().fg(MUTED)
}

fn key_style() -> Style {
    Style::default()
        .fg(BG)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

fn red() -> Style {
    Style::default().fg(RED)
}

fn yellow() -> Style {
    Style::default().fg(YELLOW)
}

fn green() -> Style {
    Style::default().fg(GREEN)
}

fn border_style(focused: bool) -> Style {
    Style::default().fg(if focused { ACCENT } else { BORDER })
}

fn row_highlight(focused: bool) -> Style {
    if focused {
        Style::default()
            .fg(TEXT)
            .bg(SELECTED_BG)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(TEXT).bg(Color::Rgb(20, 27, 39))
    }
}

fn yes_style(value: bool) -> Style {
    if value {
        Style::default().fg(GREEN)
    } else {
        muted()
    }
}

fn status_style(status: &str) -> Style {
    match status {
        "approved" | "attached" | "connected" => Style::default().fg(GREEN),
        "pending" | "connecting" | "busy" | "attaching" | "detaching" => {
            Style::default().fg(YELLOW)
        }
        "rejected" | "error" => Style::default().fg(RED),
        _ => muted(),
    }
}

fn panel_block(title: impl Into<String>, focused: bool) -> Block<'static> {
    let title = title.into();
    let title_style = if focused {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(MUTED).add_modifier(Modifier::BOLD)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style(focused))
        .style(base())
        .padding(Padding::horizontal(1))
        .title(Line::from(Span::styled(format!(" {title} "), title_style)))
}

fn local_port_status(port: &PortState) -> (String, Style) {
    if port.error.is_some() {
        ("error".into(), red())
    } else if !port.present {
        ("kosong".into(), muted())
    } else if port.exported && port.in_use {
        ("dipakai".into(), yellow())
    } else if port.exported {
        ("siap".into(), green())
    } else {
        ("terpasang".into(), yellow())
    }
}

fn remote_port_status(port: &ClientPort) -> (String, Style) {
    if port.port.error.is_some() {
        return ("error".into(), red());
    }
    if let Some(attachment) = &port.attachment {
        if attachment.error.is_some() || attachment.status == "error" {
            return ("gagal".into(), red());
        }
        let label = match attachment.status.as_str() {
            "attached" => "terhubung".to_string(),
            "attaching" => "menghubungkan".to_string(),
            "detaching" => "melepas".to_string(),
            other => other.to_string(),
        };
        return (label, status_style(&attachment.status));
    }
    if !port.client_enabled {
        ("nonaktif".into(), muted())
    } else if !port.port.present || !port.port.exported {
        ("menunggu".into(), muted())
    } else if port.port.in_use {
        ("sibuk".into(), yellow())
    } else {
        ("siap".into(), green())
    }
}

fn device_label(port: &PortState) -> String {
    if let Some(device) = &port.device {
        let name = device
            .product
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "USB device".into());
        format!("{name} [{}]", device.vid_pid)
    } else if port.is_hub {
        "(hub)".into()
    } else {
        "-".into()
    }
}

fn on_off_marker(value: bool) -> &'static str {
    if value {
        "● on"
    } else {
        "○ off"
    }
}

fn link_spans<T>(label: &str, remote: &Remote<T>) -> Vec<Span<'static>> {
    let (color, text) = if remote.error.is_some() {
        (RED, "offline")
    } else if remote.data.is_some() {
        (GREEN, "online")
    } else {
        (YELLOW, "connecting")
    };
    vec![
        Span::styled("● ", Style::default().fg(color)),
        Span::styled(format!("{label} "), muted()),
        Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn unit_summary(status: Option<&UnitStatus>) -> (&'static str, Color, &'static str) {
    match status {
        None => ("◌", MUTED, "memeriksa"),
        Some(status) if status.active == "unknown" => ("◌", MUTED, "tidak diketahui"),
        Some(status) if !status.installed() => ("○", MUTED, "tidak terpasang"),
        Some(status) if status.is_active() => ("●", GREEN, "aktif"),
        Some(status) if status.active == "failed" => ("●", RED, "gagal"),
        Some(_) => ("○", YELLOW, "nonaktif"),
    }
}

fn unit_spans(label: &str, status: Option<&UnitStatus>) -> Vec<Span<'static>> {
    let (dot, color, text) = unit_summary(status);
    vec![
        Span::styled(format!("{dot} "), Style::default().fg(color)),
        Span::styled(format!("{label} "), muted()),
        Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn separator() -> Span<'static> {
    Span::styled("  ·  ", Style::default().fg(DIM))
}

fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(base()), area);
    if area.width < 56 || area.height < 16 {
        frame.render_widget(
            Paragraph::new("Terminal terlalu kecil (min 56x16).")
                .style(Style::default().fg(YELLOW).bg(BG))
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    render_nav(frame, chunks[0], app);
    render_status_bar(frame, chunks[1], app);
    match app.screen {
        Screen::Node => render_node_screen(frame, chunks[2], app),
        Screen::Client => render_client_screen(frame, chunks[2], app),
        Screen::System => render_system_screen(frame, chunks[2], app),
        Screen::Usbguard => render_usbguard_screen(frame, chunks[2], app),
        Screen::Settings => render_settings_screen(frame, chunks[2], app),
    }
    render_footer(frame, chunks[3], chunks[4], app);
    if app.help {
        render_help(frame, area);
    }
    if let Some(input) = &app.input {
        render_input(frame, area, input);
    }
}

fn render_nav(frame: &mut Frame, area: Rect, app: &App) {
    let tab = |key: &str, label: &str, active: bool, dirty: bool| -> Span<'static> {
        let mut text = format!(" {key} {label} ");
        if dirty {
            text.push('●');
            text.push(' ');
        }
        if active {
            Span::styled(
                text,
                Style::default()
                    .fg(BG)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(text, Style::default().fg(MUTED))
        }
    };
    let line = Line::from(vec![
        Span::styled(
            " ◆ ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "usbflow",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        tab("1", "Kirim", app.screen == Screen::Node, false),
        Span::raw(" "),
        tab("2", "Terima", app.screen == Screen::Client, false),
        Span::raw(" "),
        tab("3", "Sistem", app.screen == Screen::System, false),
        Span::raw(" "),
        tab(
            "4",
            "Atur",
            app.screen == Screen::Settings,
            app.editor.dirty,
        ),
        Span::raw(" "),
        tab("5", "USBGuard", app.screen == Screen::Usbguard, false),
    ]);
    frame.render_widget(Paragraph::new(line).style(base()), area);
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![Span::raw(" ")];
    spans.extend(link_spans("kirim", &app.node));
    spans.push(separator());
    spans.extend(link_spans("terima", &app.client));
    spans.push(separator());
    let service = app.system_status.as_ref().map(|status| &status.service);
    spans.extend(unit_spans("service", service));
    spans.push(separator());
    let usbguard = app.system_status.as_ref().map(|status| &status.usbguard);
    spans.extend(unit_spans("usbguard", usbguard));
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_node_screen(frame: &mut Frame, area: Rect, app: &App) {
    let Some(snapshot) = &app.node.data else {
        render_unavailable(
            frame,
            area,
            "Kirim",
            &app.node_endpoint.url,
            app.node.error.as_deref(),
        );
        return;
    };
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
        Constraint::Length(7),
    ])
    .split(area);
    render_node_summary(frame, chunks[0], snapshot, app.node.error.as_deref());
    render_node_ports(frame, chunks[1], app, snapshot);
    render_node_detail(frame, chunks[2], app, snapshot);
    render_node_clients(frame, chunks[3], app, snapshot);
}

fn render_node_summary(
    frame: &mut Frame,
    area: Rect,
    snapshot: &NodeSnapshot,
    error: Option<&str>,
) {
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            snapshot.node.name.clone(),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  {}  ·  {}", snapshot.node.node_id, snapshot.node.listen),
            muted(),
        ),
    ];
    if let Some(advertise) = snapshot
        .node
        .advertise
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        spans.push(Span::styled(format!("  ·  advertise {advertise}"), muted()));
    }
    spans.push(Span::styled(
        format!("  ·  v{}", snapshot.node.version),
        Style::default().fg(DIM),
    ));
    if let Some(error) = error {
        spans.push(Span::styled(format!("  ! {error}"), red()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_node_ports(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let focused = app.node_panel == NodePanel::Ports;
    let block = panel_block(format!("Port USB · {}", snapshot.ports.len()), focused);
    if snapshot.ports.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("Tidak ada port USB", muted())))
                .block(block)
                .style(base()),
            area,
        );
        return;
    }
    let header = Row::new(vec!["ON", "PORT", "STATUS", "PERANGKAT"])
        .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snapshot
        .ports
        .iter()
        .map(|port| {
            let (status, style) = local_port_status(port);
            Row::new(vec![
                Cell::from(on_off_marker(port.enabled)).style(yes_style(port.enabled)),
                Cell::from(port.busid.clone()).style(Style::default().fg(TEXT)),
                Cell::from(status).style(style),
                Cell::from(device_label(port)),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(5),
        Constraint::Length(8),
        Constraint::Length(12),
        Constraint::Min(16),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(1)
        .row_highlight_style(row_highlight(focused));
    let mut state = TableState::default();
    state.select(Some(app.node_port_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_node_detail(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let Some(port) = snapshot.ports.get(app.node_port_sel) else {
        return;
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            format!(" {}", port.busid),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(device) = &port.device {
        spans.push(Span::styled(
            format!(
                "  {}  {}",
                device.vid_pid,
                device.product.as_deref().unwrap_or("")
            ),
            Style::default().fg(TEXT),
        ));
        if let Some(serial) = device.serial.as_deref().filter(|value| !value.is_empty()) {
            spans.push(Span::styled(format!("  serial {serial}"), muted()));
        }
        spans.push(Span::styled(
            format!(
                "  bus {} dev {} iface {}",
                device.busnum, device.devnum, device.interfaces
            ),
            Style::default().fg(DIM),
        ));
    } else {
        spans.push(Span::styled("  kosong", muted()));
    }
    if port.is_hub {
        spans.push(Span::styled("  hub", muted()));
    }
    if let Some(error) = &port.error {
        spans.push(Span::styled(format!("  ! {error}"), red()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_node_clients(frame: &mut Frame, area: Rect, app: &App, snapshot: &NodeSnapshot) {
    let focused = app.node_panel == NodePanel::Clients;
    let block = panel_block(format!("Peer tujuan · {}", snapshot.clients.len()), focused);
    if snapshot.clients.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Belum ada peer · tekan a untuk menambah",
                muted(),
            )))
            .block(block)
            .style(base()),
            area,
        );
        return;
    }
    let header = Row::new(vec!["ENDPOINT", "STATUS", "KETERANGAN"])
        .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snapshot
        .clients
        .iter()
        .map(|client| {
            let status = if client.connected {
                "terhubung".to_string()
            } else {
                client.status.clone()
            };
            Row::new(vec![
                Cell::from(client.endpoint.clone()).style(Style::default().fg(TEXT)),
                Cell::from(status).style(status_style(&client.status)),
                Cell::from(client.message.clone().unwrap_or_default()).style(muted()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(24),
        Constraint::Length(12),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(1)
        .row_highlight_style(row_highlight(focused));
    let mut state = TableState::default();
    state.select(Some(app.node_client_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_screen(frame: &mut Frame, area: Rect, app: &App) {
    let Some(snapshot) = &app.client.data else {
        render_unavailable(
            frame,
            area,
            "Terima",
            &app.client_endpoint.url,
            app.client.error.as_deref(),
        );
        return;
    };
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(area);
    render_client_summary(frame, chunks[0], snapshot, app.client.error.as_deref());
    render_client_nodes(frame, chunks[1], app, snapshot);
    render_client_ports(frame, chunks[2], app, snapshot);
    render_client_detail(frame, chunks[3], app, snapshot);
}

fn render_client_summary(
    frame: &mut Frame,
    area: Rect,
    snapshot: &ClientSnapshot,
    error: Option<&str>,
) {
    let online = snapshot.nodes.iter().filter(|node| node.connected).count();
    let approve_color = if snapshot.auto_approve { GREEN } else { YELLOW };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled("auto-approve ", muted()),
        Span::styled(
            if snapshot.auto_approve { "on" } else { "off" },
            Style::default()
                .fg(approve_color)
                .add_modifier(Modifier::BOLD),
        ),
        separator(),
        Span::styled("peer ", muted()),
        Span::styled(snapshot.nodes.len().to_string(), Style::default().fg(TEXT)),
        separator(),
        Span::styled("online ", muted()),
        Span::styled(
            online.to_string(),
            Style::default().fg(if online > 0 { GREEN } else { MUTED }),
        ),
    ];
    if let Some(error) = error {
        spans.push(Span::styled(format!("  ! {error}"), red()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_client_nodes(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let focused = app.client_panel == ClientPanel::Nodes;
    let block = panel_block(format!("Peer · {}", snapshot.nodes.len()), focused);
    if snapshot.nodes.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Belum ada peer terhubung",
                muted(),
            )))
            .block(block)
            .style(base()),
            area,
        );
        return;
    }
    let header = Row::new(vec!["ON", "STATUS", "PEER", "ALAMAT"])
        .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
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
                Cell::from(on_off_marker(node.enabled)).style(yes_style(node.enabled)),
                Cell::from(node.status.clone()).style(status_style(&node.status)),
                Cell::from(name).style(Style::default().fg(TEXT)),
                Cell::from(node.peer.clone()).style(muted()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(5),
        Constraint::Length(10),
        Constraint::Min(12),
        Constraint::Min(12),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(1)
        .row_highlight_style(row_highlight(focused));
    let mut state = TableState::default();
    state.select(Some(app.client_node_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_ports(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let focused = app.client_panel == ClientPanel::Ports;
    let selected_node = snapshot.nodes.get(app.client_node_sel);
    let title = selected_node
        .map(|node| format!("Port {} · {}", node.node_id, node.ports.len()))
        .unwrap_or_else(|| "Port".into());
    let block = panel_block(title, focused);
    let Some(node) = selected_node else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("Pilih peer", muted())))
                .block(block)
                .style(base()),
            area,
        );
        return;
    };
    if node.ports.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("Tidak ada port", muted())))
                .block(block)
                .style(base()),
            area,
        );
        return;
    }
    let header = Row::new(vec!["ON", "PORT", "STATUS", "VHCI", "PERANGKAT"])
        .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = node
        .ports
        .iter()
        .map(|port| {
            let (status, style) = remote_port_status(port);
            let vhci = port
                .attachment
                .as_ref()
                .map(|attachment| attachment.vhci_port.to_string())
                .unwrap_or_else(|| "-".into());
            Row::new(vec![
                Cell::from(on_off_marker(port.client_enabled))
                    .style(yes_style(port.client_enabled)),
                Cell::from(port.port.busid.clone()).style(Style::default().fg(TEXT)),
                Cell::from(status).style(style),
                Cell::from(vhci).style(muted()),
                Cell::from(device_label(&port.port)),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(5),
        Constraint::Length(8),
        Constraint::Length(12),
        Constraint::Length(4),
        Constraint::Min(16),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(1)
        .row_highlight_style(row_highlight(focused));
    let mut state = TableState::default();
    state.select(Some(app.client_port_sel));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_client_detail(frame: &mut Frame, area: Rect, app: &App, snapshot: &ClientSnapshot) {
    let Some(node) = snapshot.nodes.get(app.client_node_sel) else {
        return;
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            format!(" {}", node.name),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(port) = node.ports.get(app.client_port_sel) {
        spans.push(Span::styled(
            format!("  {}", port.port.busid),
            Style::default().fg(TEXT),
        ));
        if let Some(device) = &port.port.device {
            spans.push(Span::styled(
                format!(
                    "  {}  {}",
                    device.vid_pid,
                    device.product.as_deref().unwrap_or("")
                ),
                Style::default().fg(TEXT),
            ));
        }
        if let Some(attachment) = &port.attachment {
            let mut text = format!("  vhci={} ({})", attachment.vhci_port, attachment.status);
            if !attachment.vid_pid.is_empty() {
                text.push_str(&format!(" {}", attachment.vid_pid));
            }
            spans.push(Span::styled(text, status_style(&attachment.status)));
            if let Some(error) = &attachment.error {
                spans.push(Span::styled(format!("  ! {error}"), red()));
            }
        }
        if let Some(error) = &port.port.error {
            spans.push(Span::styled(format!("  ! {error}"), red()));
        }
    } else {
        spans.push(Span::styled(
            format!("  peer={} · terakhir {}s", node.peer, node.last_seen_secs),
            muted(),
        ));
        if !node.connected {
            spans.push(Span::styled("  terputus", red()));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_usbguard_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(4)]).split(area);
    let Some(snapshot) = app.usbguard.data.as_ref() else {
        render_unavailable(
            frame,
            area,
            "USBGuard",
            &format!("{}/api/usbguard", app.node_endpoint.url),
            app.usbguard.error.as_deref(),
        );
        return;
    };
    if !snapshot.available {
        let block = panel_block("USBGuard", false);
        let message = snapshot
            .error
            .clone()
            .unwrap_or_else(|| "daemon atau CLI USBGuard tidak tersedia".into());
        let lines = vec![
            Line::from(Span::styled(
                "USBGuard tidak tersedia",
                Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(message, muted())),
            Line::from(""),
            Line::from(Span::styled(
                "usbflow tetap berjalan memakai fallback otorisasi sysfs; pasang dan jalankan usbguard.service untuk mengelola kebijakan.",
                muted(),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(base())
                .wrap(Wrap { trim: true }),
            chunks[1],
        );
        return;
    }

    let panel_name = match app.guard_panel {
        GuardPanel::Devices => "Perangkat",
        GuardPanel::Rules => "Aturan",
        GuardPanel::Parameters => "Parameter",
    };
    let mode = if app.guard_permanent {
        Span::styled("permanen", Style::default().fg(YELLOW))
    } else {
        Span::styled("sementara", Style::default().fg(MUTED))
    };
    let mut summary = vec![
        Span::raw(" "),
        Span::styled("panel ", muted()),
        Span::styled(
            format!("{panel_name} (Tab)"),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        separator(),
        Span::styled("mode ", muted()),
        mode,
        separator(),
        Span::styled("auto-authorize ", muted()),
        Span::styled(
            if snapshot.auto_authorize { "on" } else { "off" },
            if snapshot.auto_authorize {
                Style::default().fg(GREEN)
            } else {
                muted()
            },
        ),
        separator(),
        Span::styled(
            format!(
                "{} device · {} aturan",
                snapshot.devices.len(),
                snapshot.rules.len()
            ),
            muted(),
        ),
    ];
    if let Some(error) = &snapshot.error {
        summary.push(Span::styled(format!("  ! {error}"), red()));
    }
    frame.render_widget(Paragraph::new(Line::from(summary)).style(base()), chunks[0]);

    match app.guard_panel {
        GuardPanel::Devices => {
            let rows: Vec<Row> = snapshot
                .devices
                .iter()
                .map(|device| {
                    let mut meta = Vec::new();
                    if let Some(vid_pid) = &device.vid_pid {
                        meta.push(vid_pid.clone());
                    }
                    if let Some(port) = &device.via_port {
                        meta.push(format!("port {port}"));
                    }
                    if let Some(serial) = &device.serial {
                        meta.push(format!("serial {serial}"));
                    }
                    if let Some(label) = &device.label {
                        meta.push(format!("label {label}"));
                    }
                    Row::new(vec![
                        Cell::from(device.id.to_string()).style(muted()),
                        Cell::from(device.target.clone()).style(target_style(&device.target)),
                        Cell::from(device.name.clone().unwrap_or_else(|| "(tanpa nama)".into()))
                            .style(Style::default().fg(TEXT)),
                        Cell::from(meta.join(" · ")).style(muted()),
                    ])
                })
                .collect();
            render_guard_table(
                frame,
                chunks[1],
                "Perangkat USBGuard",
                ["ID", "TARGET", "PERANGKAT", "INFO"],
                [
                    Constraint::Length(6),
                    Constraint::Length(9),
                    Constraint::Min(16),
                    Constraint::Length(28),
                ],
                rows,
                app.guard_device_sel,
            );
        }
        GuardPanel::Rules => {
            let rows: Vec<Row> = snapshot
                .rules
                .iter()
                .map(|rule| {
                    Row::new(vec![
                        Cell::from(rule.id.to_string()).style(muted()),
                        Cell::from(rule.target.clone()).style(target_style(&rule.target)),
                        Cell::from(rule.rule.clone()).style(Style::default().fg(TEXT)),
                    ])
                })
                .collect();
            render_guard_table(
                frame,
                chunks[1],
                "Aturan USBGuard",
                ["ID", "TARGET", "ATURAN"],
                [
                    Constraint::Length(6),
                    Constraint::Length(9),
                    Constraint::Min(24),
                ],
                rows,
                app.guard_rule_sel,
            );
        }
        GuardPanel::Parameters => {
            let rows: Vec<Row> = snapshot
                .parameters
                .iter()
                .map(|parameter| {
                    Row::new(vec![
                        Cell::from(parameter.name.clone()).style(muted()),
                        Cell::from(parameter.value.clone())
                            .style(Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
                    ])
                })
                .collect();
            render_guard_table(
                frame,
                chunks[1],
                "Parameter USBGuard",
                ["NAMA", "NILAI"],
                [Constraint::Length(24), Constraint::Min(16)],
                rows,
                app.guard_param_sel,
            );
        }
    }
}

fn target_style(target: &str) -> Style {
    match target {
        "allow" => Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        "block" => Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
        "reject" => Style::default().fg(RED).add_modifier(Modifier::BOLD),
        _ => muted(),
    }
}

fn render_guard_table<const N: usize>(
    frame: &mut Frame,
    area: Rect,
    title: &'static str,
    headers: [&'static str; N],
    widths: [Constraint; N],
    rows: Vec<Row>,
    selection: usize,
) {
    let block = panel_block(title, true);
    if rows.is_empty() {
        let text = "Tidak ada data. Tekan r untuk menyegarkan.";
        frame.render_widget(
            Paragraph::new(Span::styled(text, muted()))
                .block(block)
                .style(base()),
            area,
        );
        return;
    }
    let header = Row::new(headers).style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(2)
        .row_highlight_style(row_highlight(true));
    let mut state = TableState::default();
    state.select(Some(selection));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_system_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Min(6),
        Constraint::Length(1),
        Constraint::Min(6),
    ])
    .split(area);
    let service = app.system_status.as_ref().map(|status| &status.service);
    let usbguard = app.system_status.as_ref().map(|status| &status.usbguard);
    render_unit_card(
        frame,
        chunks[0],
        UnitKind::Daemon,
        service,
        app.system_focus == SystemFocus::Service,
        app,
    );
    render_unit_card(
        frame,
        chunks[2],
        UnitKind::Usbguard,
        usbguard,
        app.system_focus == SystemFocus::Usbguard,
        app,
    );
}

fn render_unit_card(
    frame: &mut Frame,
    area: Rect,
    kind: UnitKind,
    status: Option<&UnitStatus>,
    focused: bool,
    app: &App,
) {
    let (dot, color, label) = unit_summary(status);
    let mut status_spans = vec![
        Span::styled(
            format!("{dot} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(status) = status {
        if status.installed() {
            let (enabled_label, enabled_color) = match status.enabled.as_str() {
                "enabled" | "enabled-runtime" => ("enabled", GREEN),
                "disabled" => ("disabled", MUTED),
                "static" => ("static", MUTED),
                "masked" => ("masked", RED),
                _ => ("unknown", YELLOW),
            };
            status_spans.push(Span::styled("   ·   ", Style::default().fg(DIM)));
            status_spans.push(Span::styled("● ", Style::default().fg(enabled_color)));
            status_spans.push(Span::styled(
                enabled_label,
                Style::default().fg(enabled_color),
            ));
        }
    }
    let detail = match kind {
        UnitKind::Daemon => {
            let config = if is_service_config(&app.editor.path) {
                "config default"
            } else {
                "config kustom"
            };
            format!("{DAEMON_SERVICE} · {config}")
        }
        UnitKind::Usbguard => {
            let auth = if app.editor.draft.auto_authorize {
                "on"
            } else {
                "off"
            };
            format!("{USBGUARD_SERVICE} · auto-authorize {auth}")
        }
    };
    let mut lines = vec![
        Line::from(status_spans),
        Line::from(""),
        Line::from(Span::styled(detail, muted())),
    ];
    if focused {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(" Space ", key_style()),
            Span::styled("aktif/nonaktif   ", muted()),
            Span::styled(" e ", key_style()),
            Span::styled("enable/disable   ", muted()),
            Span::styled(" p ", key_style()),
            Span::styled("restart", muted()),
        ]));
    }
    let block = panel_block(kind.label(), focused).padding(Padding::new(1, 1, 1, 0));
    frame.render_widget(Paragraph::new(lines).block(block).style(base()), area);
}

fn render_settings_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(4)]).split(area);
    render_settings_summary(frame, chunks[0], app);
    render_config_fields(frame, chunks[1], app);
}

fn render_settings_summary(frame: &mut Frame, area: Rect, app: &App) {
    let status = app.editor.status();
    let color = match status {
        "gagal dibaca" => RED,
        "belum disimpan" => YELLOW,
        "belum ada file" => MUTED,
        _ => GREEN,
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled("config ", muted()),
        Span::styled(
            app.editor.path.display().to_string(),
            Style::default().fg(TEXT),
        ),
        Span::styled("  ·  ", Style::default().fg(DIM)),
        Span::styled(
            format!("● {status}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(warning) = &app.editor.warning {
        spans.push(Span::styled(format!("  ! {warning}"), red()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base()), area);
}

fn render_config_fields(frame: &mut Frame, area: Rect, app: &App) {
    let block = panel_block("Pengaturan", true);
    let header = Row::new(vec!["SETELAN", "NILAI"])
        .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = CONFIG_FIELDS
        .iter()
        .map(|field| {
            let value = field.display(&app.editor.draft);
            let value_style = if field.is_bool() {
                yes_style(value == "on")
            } else if value == "(tidak diset)" || value == "(tidak ada)" {
                muted()
            } else {
                Style::default().fg(TEXT)
            };
            Row::new(vec![
                Cell::from(field.label()).style(muted()),
                Cell::from(value).style(value_style),
            ])
        })
        .collect();
    let table = Table::new(rows, [Constraint::Length(27), Constraint::Min(16)])
        .header(header)
        .block(block)
        .style(base())
        .column_spacing(2)
        .row_highlight_style(row_highlight(true));
    let mut state = TableState::default();
    state.select(Some(app.editor.selection));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_unavailable(frame: &mut Frame, area: Rect, role: &str, url: &str, error: Option<&str>) {
    let mut lines = vec![
        Line::from(Span::styled(
            format!("{role} belum tersambung"),
            Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(url.to_string(), Style::default().fg(ACCENT))),
    ];
    if let Some(error) = error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(error.to_string(), red())));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("r untuk coba lagi", muted())));
    let block = panel_block(role, false).border_style(Style::default().fg(if error.is_some() {
        RED
    } else {
        BORDER
    }));
    let paragraph = Paragraph::new(lines)
        .block(block)
        .style(base())
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, area);
}

fn render_footer(frame: &mut Frame, hint_area: Rect, flash_area: Rect, app: &App) {
    let hints = match (app.screen, app.node_panel, app.client_panel) {
        (Screen::Node, NodePanel::Ports, _) => {
            "↑↓ pilih · Space on/off · Tab peer · 1-4 layar · ? bantuan · q keluar"
        }
        (Screen::Node, NodePanel::Clients, _) => {
            "↑↓ pilih · a tambah · d hapus · Tab port · 1-4 · ? bantuan · q keluar"
        }
        (Screen::Client, _, ClientPanel::Nodes) => {
            "↑↓ pilih · a approve · x reject · Space on/off · d detach · Tab port"
        }
        (Screen::Client, _, ClientPanel::Ports) => {
            "↑↓ pilih · Space attach · Tab peer · 1-4 · ? bantuan · q keluar"
        }
        (Screen::System, _, _) => "↑↓ pilih · 1-5 layar · ? bantuan · q keluar",
        (Screen::Usbguard, _, _) => {
            "↑↓ pilih · Tab panel · p permanen · 1-5 layar · ? bantuan · q keluar"
        }
        (Screen::Settings, _, _) => {
            "↑↓ pilih · Enter ubah · s simpan · 1-5 layar · ? bantuan · q keluar"
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(format!(" {hints}"), muted()))).style(base()),
        hint_area,
    );
    let message = match app.active_flash() {
        Some(flash) => {
            let color = if flash.error { RED } else { GREEN };
            let marker = if flash.error { "✗" } else { "✓" };
            Line::from(Span::styled(
                format!(" {marker} {}", flash.text),
                Style::default().fg(color),
            ))
        }
        None => Line::from(""),
    };
    frame.render_widget(Paragraph::new(message).style(base()), flash_area);
}

fn render_help(frame: &mut Frame, area: Rect) {
    let width = area.width.saturating_sub(4).clamp(48, 78);
    let heading = |text: &'static str| {
        Line::from(Span::styled(
            text,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ))
    };
    let lines = vec![
        heading("Umum"),
        Line::from(Span::styled(
            "  q keluar · r segar · 1 Kirim · 2 Terima · 3 Sistem · 4 Atur · 5 USBGuard",
            Style::default().fg(TEXT),
        )),
        Line::from(""),
        heading("Kirim / Terima"),
        Line::from(Span::styled(
            "  ↑↓ pilih · Space toggle · Tab panel",
            Style::default().fg(TEXT),
        )),
        Line::from(Span::styled(
            "  Kirim: a tambah peer · d hapus peer",
            Style::default().fg(TEXT),
        )),
        Line::from(Span::styled(
            "  Terima: a approve · x reject · d detach",
            Style::default().fg(TEXT),
        )),
        Line::from(""),
        heading("Sistem"),
        Line::from(Span::styled(
            "  Space aktif/nonaktif · e enable/disable · p restart",
            Style::default().fg(TEXT),
        )),
        Line::from(""),
        heading("USBGuard"),
        Line::from(Span::styled(
            "  Tab panel · p permanen/sementara · ↑↓ pilih",
            Style::default().fg(TEXT),
        )),
        Line::from(Span::styled(
            "  Device: a allow · b block · x reject",
            Style::default().fg(TEXT),
        )),
        Line::from(Span::styled(
            "  Aturan: a tambah · d hapus   ·   Parameter: Enter/Space ubah",
            Style::default().fg(TEXT),
        )),
        Line::from(""),
        heading("Atur"),
        Line::from(Span::styled(
            "  Enter/Space ubah · s simpan & terapkan",
            Style::default().fg(TEXT),
        )),
    ];
    let height = (lines.len() as u16 + 2).min(area.height);
    let rect = centered_rect(area, width, height);
    frame.render_widget(Clear, rect);
    let block = panel_block("Bantuan", true);
    frame.render_widget(Paragraph::new(lines).block(block).style(base()), rect);
}

fn render_input(frame: &mut Frame, area: Rect, input: &InputState) {
    let width = area.width.saturating_sub(4).clamp(36, 76);
    let rect = centered_rect(area, width, 5);
    frame.render_widget(Clear, rect);
    let title = match input.target {
        InputTarget::AddPeer => "Tambah peer",
        InputTarget::Config(_) => "Ubah setelan",
        InputTarget::UsbguardRule => "Tambah aturan USBGuard",
    };
    let lines = vec![
        Line::from(Span::styled(input.prompt.as_str(), muted())),
        Line::from(vec![
            Span::styled(
                "› ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(input.value.clone(), Style::default().fg(TEXT)),
            Span::styled("█", Style::default().fg(ACCENT)),
        ]),
    ];
    let block = panel_block(title, true).padding(Padding::new(1, 1, 1, 0));
    frame.render_widget(Paragraph::new(lines).block(block).style(base()), rect);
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
    fn unit_status_reports_installed_and_state() {
        let missing = UnitStatus {
            active: "inactive".into(),
            enabled: "not-found".into(),
        };
        assert!(!missing.installed());
        assert!(!missing.is_active());
        assert!(!missing.is_enabled());

        let active = UnitStatus {
            active: "active".into(),
            enabled: "enabled".into(),
        };
        assert!(active.installed());
        assert!(active.is_active());
        assert!(active.is_enabled());

        assert!(!UnitStatus::unknown().installed());
    }

    #[test]
    fn system_screen_keys_dispatch_unit_actions() {
        let dir = tempfile::tempdir().unwrap();
        let editor = ConfigEditor::load(dir.path().join("peer.toml"));
        let send = HttpEndpoint::parse("http://127.0.0.1:8080/send").unwrap();
        let receive = HttpEndpoint::parse("http://127.0.0.1:8080/receive").unwrap();
        let mut app = App::new(send, receive, editor);
        let (tx, rx) = mpsc::channel();
        let node_force = AtomicBool::new(false);
        let client_force = AtomicBool::new(false);
        let guard_force = AtomicBool::new(false);

        app.screen = Screen::System;
        app.system_focus = SystemFocus::Service;
        app.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ActionJob::Unit {
                kind: UnitKind::Daemon,
                op: UnitOp::ToggleActive,
                ..
            }
        ));

        app.system_focus = SystemFocus::Usbguard;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ActionJob::Unit {
                kind: UnitKind::Usbguard,
                op: UnitOp::ToggleEnabled,
                ..
            }
        ));
    }

    #[test]
    fn usbguard_screen_dispatches_device_rule_and_parameter_actions() {
        let dir = tempfile::tempdir().unwrap();
        let editor = ConfigEditor::load(dir.path().join("peer.toml"));
        let send = HttpEndpoint::parse("http://127.0.0.1:8080/send").unwrap();
        let receive = HttpEndpoint::parse("http://127.0.0.1:8080/receive").unwrap();
        let mut app = App::new(send, receive, editor);
        app.usbguard.data = Some(UsbguardSnapshot {
            available: true,
            error: None,
            auto_authorize: true,
            devices: vec![UsbguardRule {
                id: 7,
                target: "block".into(),
                rule: "block id 1234:5678".into(),
                name: Some("Phone".into()),
                serial: None,
                vid_pid: Some("1234:5678".into()),
                via_port: Some("1-2".into()),
                label: None,
            }],
            rules: vec![UsbguardRule {
                id: 9,
                target: "block".into(),
                rule: "block via-port \"1-2\" label \"usbflow\"".into(),
                name: None,
                serial: None,
                vid_pid: None,
                via_port: Some("1-2".into()),
                label: Some("usbflow".into()),
            }],
            parameters: vec![UsbguardParameter {
                name: "ImplicitPolicyTarget".into(),
                value: "block".into(),
            }],
        });
        app.screen = Screen::Usbguard;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE),
            &mpsc::channel().0,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            &AtomicBool::new(false),
        );
        let (tx, rx) = mpsc::channel();
        let node_force = AtomicBool::new(false);
        let client_force = AtomicBool::new(false);
        let guard_force = AtomicBool::new(false);

        app.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        assert!(app.guard_permanent);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        let ActionJob::Http(request) = rx.try_recv().unwrap() else {
            panic!("expected HTTP action");
        };
        assert_eq!(request.path, "/api/usbguard/devices");
        assert_eq!(request.body["id"], 7);
        assert_eq!(request.body["target"], "allow");
        assert_eq!(request.body["permanent"], true);

        app.guard_panel = GuardPanel::Rules;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        let Some(input) = app.input.take() else {
            panic!("expected rule input");
        };
        app.submit_input(
            InputState {
                value: "allow id 1234:5678".into(),
                ..input
            },
            &tx,
        );
        let ActionJob::Http(request) = rx.try_recv().unwrap() else {
            panic!("expected HTTP action");
        };
        assert_eq!(request.path, "/api/usbguard/rules");
        assert_eq!(request.body["action"], "append");
        assert_eq!(request.body["temporary"], false);

        app.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        let ActionJob::Http(request) = rx.try_recv().unwrap() else {
            panic!("expected HTTP action");
        };
        assert_eq!(request.body["action"], "remove");
        assert_eq!(request.body["id"], 9);

        app.guard_panel = GuardPanel::Parameters;
        app.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            &node_force,
            &client_force,
            &guard_force,
        );
        let ActionJob::Http(request) = rx.try_recv().unwrap() else {
            panic!("expected HTTP action");
        };
        assert_eq!(request.path, "/api/usbguard/parameters");
        assert_eq!(request.body["name"], "ImplicitPolicyTarget");
        assert_eq!(request.body["value"], "reject");
    }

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
    fn reads_listen_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        fs::write(&path, "listen = \"0.0.0.0:9123\"\n").unwrap();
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
                    "listen": "10.8.0.1:3240",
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

        let mut editor = ConfigEditor::load(path.clone());
        ConfigField::PeerId
            .apply(&mut editor.draft, "rumah")
            .unwrap();
        ConfigField::Name
            .apply(&mut editor.draft, "Laptop Rumah")
            .unwrap();
        ConfigField::Listen
            .apply(&mut editor.draft, "10.8.0.1:3240")
            .unwrap();
        ConfigField::Advertise
            .apply(&mut editor.draft, "10.8.0.1:3240")
            .unwrap();
        ConfigField::Peers
            .apply(&mut editor.draft, "10.8.0.2:3240, 10.8.0.3:3240")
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
        assert!(ConfigField::AutoAuthorize.toggle(&mut editor.draft));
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
        editor.dirty = true;
        editor.save().unwrap();
        assert!(editor.exists);
        assert!(!editor.dirty);
        assert_eq!(editor.status(), "tersimpan");

        let loaded = PeerConfig::load(&path).unwrap();
        assert_eq!(loaded.peer_id(), "rumah");
        assert_eq!(loaded.name(), "Laptop Rumah");
        assert_eq!(loaded.listen, "10.8.0.1:3240");
        assert_eq!(loaded.advertise.as_deref(), Some("10.8.0.1:3240"));
        assert_eq!(loaded.peers, ["10.8.0.2:3240", "10.8.0.3:3240"]);
        assert_eq!(loaded.state_dir, dir.path().join("state"));
        assert!(!loaded.auto_approve);
        assert!(!loaded.auto_attach);
        assert_eq!(loaded.offline_grace_secs, 9);
        assert_eq!(loaded.retry_ms, 250);
        assert_eq!(loaded.handshake_timeout_secs, 7);
        assert_eq!(loaded.max_sessions, 8);
        assert_eq!(loaded.session_poll_secs, 3);
        assert!(!loaded.modprobe);
        assert!(!loaded.auto_authorize);
        assert_eq!(loaded.log_level.as_deref(), Some("debug"));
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
    fn config_fields_reject_invalid_values() {
        let mut cfg = PeerConfig::default();
        assert!(ConfigField::Listen
            .apply(&mut cfg, "not-an-address")
            .is_err());
        assert!(ConfigField::Peers
            .apply(&mut cfg, "10.8.0.1:3240, bad:port")
            .is_err());
        assert!(ConfigField::RetryMs.apply(&mut cfg, "0").is_err());
        assert!(ConfigField::LogLevel.apply(&mut cfg, "verbose").is_err());
        assert!(ConfigField::MaxSessions.apply(&mut cfg, "0").is_err());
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
                            "listen": "127.0.0.1:3240",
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
