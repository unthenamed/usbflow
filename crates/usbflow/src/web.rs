//! Minimal HTTP server for the node/client dashboards.
//!
//! No framework and no TLS: the dashboards are meant to be bound to localhost
//! or a WireGuard/Tailscale address. Every endpoint is a short-lived HTTP/1.1
//! request, so a bounded thread-per-connection model is enough. Mutating
//! requests require a JSON content type and browser requests must be
//! same-origin, which blocks cross-site form CSRF and DNS rebinding against
//! the local dashboard.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::system;

const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 64;

pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
}

impl Request {
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).context("invalid JSON body")
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn html(body: &str) -> Self {
        Self {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn json<T: Serialize>(value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Self {
                status: 200,
                content_type: "application/json",
                body,
            },
            Err(err) => Self::error(500, format!("serialize error: {err}")),
        }
    }

    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(&serde_json::json!({ "error": message.into() }))
                .unwrap_or_else(|_| b"{\"error\":\"internal\"}".to_vec()),
        }
    }
}

pub type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

struct ActiveGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bind and serve in a background thread.
pub fn serve(addr: &str, handler: Handler, shutdown: Arc<AtomicBool>) -> Result<SocketAddr> {
    let configured_host = configured_host(addr);
    let listener =
        TcpListener::bind(addr).with_context(|| format!("cannot bind web UI on {addr}"))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    let active = Arc::new(AtomicUsize::new(0));
    thread::Builder::new()
        .name("usbflow-web".into())
        .spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                            tracing::warn!("web connection limit reached");
                            continue;
                        }
                        active.fetch_add(1, Ordering::Relaxed);
                        let handler = Arc::clone(&handler);
                        let active_ref = Arc::clone(&active);
                        let host_hint = configured_host.clone();
                        if let Err(err) =
                            thread::Builder::new()
                                .name("usbflow-http".into())
                                .spawn(move || {
                                    let _guard = ActiveGuard(&active_ref);
                                    if let Err(err) = handle(stream, handler, &host_hint) {
                                        tracing::debug!(error = %err, "http request failed");
                                    }
                                })
                        {
                            active.fetch_sub(1, Ordering::Relaxed);
                            tracing::warn!(error = %err, "cannot spawn http handler");
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "web accept failed");
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        })?;
    Ok(bound)
}

fn configured_host(addr: &str) -> Option<String> {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split_once(']').map(|(host, _)| host)
    } else {
        addr.rsplit_once(':').map(|(host, _)| host)
    }?;
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || host.parse::<IpAddr>().is_ok() {
        None
    } else {
        Some(host)
    }
}

/// Serve one HTTP connection accepted by a shared listener.
pub(crate) fn handle_connection(
    stream: TcpStream,
    handler: Handler,
    listen_addr: &str,
) -> Result<()> {
    let host_hint = configured_host(listen_addr);
    handle(stream, handler, &host_hint)
}

fn handle(stream: TcpStream, handler: Handler, host_hint: &Option<String>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let mut reader = BufReader::new(stream.try_clone()?);

    let request_line = match read_line_limited(&mut reader, MAX_REQUEST_LINE) {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            return write_response(stream, &Response::error(400, "request line too long"));
        }
        Err(err) => return Err(err.into()),
    };
    let request_line = std::str::from_utf8(&request_line)
        .context("request line is not valid UTF-8")?
        .trim_end_matches(['\r', '\n']);
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_path = parts.next().unwrap_or("/");
    let version = parts.next().unwrap_or("");
    if parts.next().is_some()
        || method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || !raw_path.starts_with('/')
        || raw_path.len() > 4096
    {
        return write_response(stream, &Response::error(400, "malformed request line"));
    }
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut host_header: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut referer: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut content_length: Option<usize> = None;
    let mut header_bytes = 0usize;
    let mut header_count = 0usize;
    loop {
        let raw = match read_line_limited(&mut reader, MAX_HEADER_BYTES) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                return write_response(stream, &Response::error(400, "unexpected end of headers"));
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                return write_response(stream, &Response::error(431, "request headers too large"));
            }
            Err(err) => return Err(err.into()),
        };
        header_bytes = header_bytes.saturating_add(raw.len());
        if header_bytes > MAX_HEADER_BYTES {
            return write_response(stream, &Response::error(431, "request headers too large"));
        }
        let text = std::str::from_utf8(&raw).context("header is not valid UTF-8")?;
        let line = text.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS {
            return write_response(stream, &Response::error(431, "too many request headers"));
        }
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return write_response(stream, &Response::error(400, "invalid header character"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return write_response(stream, &Response::error(400, "malformed header"));
        };
        let name = name.trim();
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return write_response(stream, &Response::error(400, "invalid header name"));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            if host_header.is_some() || value.is_empty() {
                return write_response(stream, &Response::error(400, "invalid Host header"));
            }
            host_header = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("origin") {
            if origin.is_some() {
                return write_response(stream, &Response::error(400, "duplicate Origin header"));
            }
            origin = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("referer") {
            if referer.is_none() {
                referer = Some(value.to_string());
            }
        } else if name.eq_ignore_ascii_case("sec-fetch-site") {
            sec_fetch_site = Some(value.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case("content-type") {
            if content_type.is_some() {
                return write_response(
                    stream,
                    &Response::error(400, "duplicate Content-Type header"),
                );
            }
            content_type = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return write_response(
                    stream,
                    &Response::error(400, "duplicate Content-Length header"),
                );
            }
            let parsed = match value.parse::<usize>() {
                Ok(parsed) => parsed,
                Err(_) => {
                    return write_response(stream, &Response::error(400, "invalid Content-Length"))
                }
            };
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return write_response(
                stream,
                &Response::error(400, "Transfer-Encoding is not supported"),
            );
        }
    }

    let host = match host_header.as_deref().and_then(parse_authority) {
        Some(host) if host_allowed(&host.host, host_hint) => host,
        _ => {
            return write_response(stream, &Response::error(403, "Host header is not allowed"));
        }
    };

    if method != "GET" && method != "HEAD" {
        // Browser CSRF / DNS-rebinding guard.
        if let Some(site) = sec_fetch_site.as_deref() {
            if !matches!(site, "same-origin" | "none") {
                return write_response(
                    stream,
                    &Response::error(403, "cross-site browser request refused"),
                );
            }
        }
        if let Some(origin) = origin.as_deref() {
            if !authority_matches_origin(origin, &host) {
                return write_response(
                    stream,
                    &Response::error(403, "Origin does not match this dashboard"),
                );
            }
        } else if let Some(referer) = referer.as_deref() {
            if !authority_matches_origin(referer, &host) {
                return write_response(
                    stream,
                    &Response::error(403, "Referer does not match this dashboard"),
                );
            }
        }
        let json_content = content_type
            .as_deref()
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .map(str::trim)
                    .map(|kind| kind.eq_ignore_ascii_case("application/json"))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !json_content {
            return write_response(
                stream,
                &Response::error(415, "POST requests must use Content-Type: application/json"),
            );
        }
    }

    let content_length = content_length.unwrap_or(0);
    if content_length > MAX_BODY {
        return write_response(stream, &Response::error(413, "request body too large"));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    let request = Request { method, path, body };
    let response = handler(&request);
    write_response(stream, &response)
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn read_line_limited<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(if out.is_empty() { None } else { Some(out) });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + pos + 1 > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request line or header too long",
                ));
            }
            out.extend_from_slice(&buf[..=pos]);
            reader.consume(pos + 1);
            return Ok(Some(out));
        }
        if out.len() + buf.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request line or header too long",
            ));
        }
        out.extend_from_slice(buf);
        let used = buf.len();
        reader.consume(used);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Authority {
    host: String,
    port: Option<u16>,
}

fn parse_authority(raw: &str) -> Option<Authority> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let ipv6: std::net::Ipv6Addr = host.parse().ok()?;
        let port = if tail.is_empty() {
            None
        } else if let Some(port) = tail.strip_prefix(':') {
            Some(parse_port(port)?)
        } else {
            return None;
        };
        return Some(Authority {
            host: ipv6.to_string(),
            port,
        });
    }
    let (host, port) = match raw.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host.to_string(), Some(parse_port(port)?)),
        Some(_) => return None,
        None => (raw.to_string(), None),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return None;
    }
    Some(Authority { host, port })
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = raw.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

fn host_allowed(host: &str, configured_host: &Option<String>) -> bool {
    if host.parse::<IpAddr>().is_ok() || host == "localhost" {
        return true;
    }
    if configured_host.as_deref() == Some(host) {
        return true;
    }
    let local = system::hostname().to_ascii_lowercase();
    if host == local || host == format!("{local}.local") {
        return true;
    }
    // Single-label LAN/Tailscale names and private suffixes cannot be used
    // for DNS-rebinding attacks against loopback from the public web.
    !host.contains('.') || host.ends_with(".local") || host.ends_with(".ts.net")
}

fn authority_matches_origin(raw: &str, host: &Authority) -> bool {
    let raw = raw.trim();
    let rest = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let authority_part = rest.split('/').next().unwrap_or("");
    let Some(origin) = parse_authority(authority_part) else {
        return false;
    };
    if origin.host != host.host {
        return false;
    }
    match (origin.port, host.port) {
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => a == 80,
        (None, Some(b)) => b == 80,
        (None, None) => true,
    }
}

fn write_response(mut stream: TcpStream, response: &Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn authority_and_origin_checks() {
        let host = parse_authority("127.0.0.1:8080").unwrap();
        assert!(authority_matches_origin("http://127.0.0.1:8080", &host));
        assert!(!authority_matches_origin("http://evil.example:8080", &host));
        assert!(!authority_matches_origin("http://127.0.0.1:9090", &host));
        assert!(parse_authority("[::1]:8080").is_some());
        assert!(parse_authority("127.0.0.1:0").is_none());
        assert!(parse_authority("fd00::1:80").is_none());
        assert!(host_allowed("127.0.0.1", &None));
        assert!(host_allowed("localhost", &None));
        assert!(host_allowed("host.tailnet.ts.net", &None));
        assert!(!host_allowed("evil.example", &None));
    }

    #[test]
    fn dashboards_do_not_construct_inline_event_handlers_from_data() {
        for html in [
            include_str!("../web/peer.html"),
            include_str!("../web/node.html"),
            include_str!("../web/client.html"),
        ] {
            assert!(!html.contains("onclick="));
            assert!(!html.contains("onchange="));
        }
    }

    #[test]
    fn post_requires_json_and_same_origin() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let handler: Handler = Arc::new(|_| Response::json(&serde_json::json!({ "ok": true })));
        let addr = serve("127.0.0.1:0", handler, Arc::clone(&shutdown)).unwrap();

        let raw = send_raw(
            addr,
            "POST /api/x HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        assert!(raw.starts_with("HTTP/1.1 403"));

        let raw = send_raw(
            addr,
            "POST /api/x HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        assert!(raw.starts_with("HTTP/1.1 415"));

        let raw = send_raw(
            addr,
            "POST /api/x HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        assert!(raw.starts_with("HTTP/1.1 200"));

        let raw = send_raw(
            addr,
            "GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
        );
        assert!(raw.starts_with("HTTP/1.1 403"));
        shutdown.store(true, Ordering::Relaxed);
    }

    fn send_raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }
}
