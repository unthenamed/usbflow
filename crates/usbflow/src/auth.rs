//! Optional pre-USB/IP authentication.
//!
//! USB/IP itself has no authentication or encryption. Because the kernel takes
//! over the raw TCP socket after `OP_REQ_IMPORT`, TLS cannot be inserted in
//! userspace. usbflow therefore offers a small token preamble *before* the
//! USB/IP handshake, and expects the transport itself to be private
//! (WireGuard, Tailscale, SSH tunnel, ...).
//!
//! Wire format:
//!
//! ```text
//! C: USBFLOW/1 AUTH <token>\n
//! S: USBFLOW/1 OK\n
//! ```
//!
//! After that the normal USB/IP PDU stream starts on the same socket.

use std::io::{self, Read, Write};
use std::net::TcpStream;

use anyhow::{bail, Context, Result};
use usbip_proto::{OpHeader, ST_NA};

const MAGIC: &[u8; 8] = b"USBFLOW/";
const LINE_PREFIX: &str = "USBFLOW/1";
const MAX_LINE: usize = 1024;
/// Upper bound for configured tokens. Fixed-size comparison below covers this
/// whole range regardless of the actual secret length.
pub const MAX_TOKEN_LEN: usize = 512;

pub enum FirstPacket {
    /// The peer authenticated successfully; read the USB/IP header next.
    Authenticated,
    /// No auth preamble was used; this is the already-read USB/IP header.
    Op(OpHeader),
}

/// Server side: inspect the first bytes of a connection.
///
/// Returns the already-read USB/IP header when authentication is disabled and
/// the peer spoke USB/IP directly.
pub fn server_handshake(
    stream: &mut TcpStream,
    required: bool,
    token: Option<&str>,
) -> Result<FirstPacket> {
    let mut first = [0u8; 8];
    stream
        .read_exact(&mut first)
        .context("connection closed before the USB/IP header")?;

    if &first == MAGIC {
        let bytes = read_line_with_prefix(stream, &first).context("reading auth line")?;
        let line = String::from_utf8(bytes).context("auth line is not valid UTF-8")?;
        let token = match token {
            Some(token) => token,
            None => {
                let _ = send_line(stream, "USBFLOW/1 ERR authentication disabled");
                bail!("client sent an auth preamble but no token is configured");
            }
        };
        match parse_auth_line(&line) {
            Ok(received) if ct_eq(received, token) => {
                send_line(stream, "USBFLOW/1 OK")?;
                stream.flush().ok();
                Ok(FirstPacket::Authenticated)
            }
            _ => {
                let _ = send_line(stream, "USBFLOW/1 ERR unauthorized");
                bail!("authentication failed");
            }
        }
    } else {
        let header = OpHeader::decode(first);
        if required {
            let _ = usbip_proto::send_op(stream, header.reply_code(), ST_NA);
            let _ = stream.flush();
            bail!("client did not authenticate");
        }
        Ok(FirstPacket::Op(header))
    }
}

/// Client side: send the token preamble and wait for the server's verdict.
pub fn client_authenticate(stream: &mut TcpStream, token: &str) -> Result<()> {
    send_line(stream, &format!("{LINE_PREFIX} AUTH {token}"))?;
    stream.flush().ok();

    let bytes =
        read_line_with_prefix(stream, &[]).context("server closed the connection during auth")?;
    let mut line = String::from_utf8(bytes).context("auth reply is not valid UTF-8")?;
    trim_newline(&mut line);
    if line == format!("{LINE_PREFIX} OK") {
        return Ok(());
    }
    if let Some(reason) = line.strip_prefix("USBFLOW/1 ERR ") {
        bail!("server rejected authentication: {reason}");
    }
    bail!("unexpected auth reply from server: {line:?}")
}

/// Constant-time comparison for shared secrets.
///
/// The loop always visits the fixed token maximum, so timing does not leak the
/// configured secret length. Tokens longer than [`MAX_TOKEN_LEN`] are rejected
/// during configuration validation.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut diff = a.len() ^ b.len();
    if a.len() > MAX_TOKEN_LEN || b.len() > MAX_TOKEN_LEN {
        return false;
    }
    for i in 0..MAX_TOKEN_LEN {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn parse_auth_line(line: &str) -> Result<&str> {
    let mut parts = line.trim_end_matches(['\r', '\n']).split_whitespace();
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(LINE_PREFIX), Some("AUTH"), Some(token), None) => Ok(token),
        _ => bail!("malformed auth line"),
    }
}

fn read_line_with_prefix(stream: &mut TcpStream, prefix: &[u8]) -> Result<Vec<u8>> {
    let mut out = prefix.to_vec();
    if out.len() >= MAX_LINE && !out.contains(&b'\n') {
        bail!("auth line too long");
    }
    let mut buf = [0u8; 1];
    while !out.contains(&b'\n') {
        if out.len() >= MAX_LINE {
            bail!("auth line too long");
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => out.push(buf[0]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("reading auth line"),
        }
    }
    Ok(out)
}

fn send_line(stream: &mut TcpStream, line: &str) -> Result<()> {
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .context("writing auth line")
}

fn trim_newline(line: &mut String) {
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || listener.accept().unwrap().0);
        let client = TcpStream::connect(addr).unwrap();
        let server = handle.join().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (client, server)
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
    }

    #[test]
    fn auth_success() {
        let (mut client, mut server) = pair();
        let handle = thread::spawn(move || {
            let first = server_handshake(&mut server, true, Some("0123456789abcdef")).unwrap();
            assert!(matches!(first, FirstPacket::Authenticated));
            // After auth the server expects a normal USB/IP header.
            let h = usbip_proto::recv_op(&mut server).unwrap();
            assert_eq!(h.code, usbip_proto::OP_REQ_DEVLIST);
        });
        client_authenticate(&mut client, "0123456789abcdef").unwrap();
        usbip_proto::send_op(&mut client, usbip_proto::OP_REQ_DEVLIST, 0).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn auth_failure() {
        let (mut client, mut server) = pair();
        let handle = thread::spawn(move || {
            assert!(server_handshake(&mut server, true, Some("0123456789abcdef")).is_err());
        });
        assert!(client_authenticate(&mut client, "wrong").is_err());
        handle.join().unwrap();
    }

    #[test]
    fn raw_usbip_without_auth() {
        let (mut client, mut server) = pair();
        let handle = thread::spawn(move || {
            let first = server_handshake(&mut server, false, None).unwrap();
            match first {
                FirstPacket::Op(h) => assert_eq!(h.code, usbip_proto::OP_REQ_DEVLIST),
                _ => panic!("expected raw op"),
            }
        });
        usbip_proto::send_op(&mut client, usbip_proto::OP_REQ_DEVLIST, 0).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn unicode_token_roundtrips_as_utf8() {
        let (mut client, mut server) = pair();
        let token = "rahasia-é-🔐-0123456789";
        let handle = thread::spawn(move || {
            let first =
                server_handshake(&mut server, true, Some("rahasia-é-🔐-0123456789")).unwrap();
            assert!(matches!(first, FirstPacket::Authenticated));
        });
        client_authenticate(&mut client, token).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn raw_usbip_is_rejected_when_auth_is_required() {
        let (mut client, mut server) = pair();
        let handle = thread::spawn(move || {
            assert!(server_handshake(&mut server, true, Some("0123456789abcdef")).is_err());
        });
        usbip_proto::send_op(&mut client, usbip_proto::OP_REQ_IMPORT, 0).unwrap();
        let header = usbip_proto::recv_op(&mut client).unwrap();
        assert_eq!(header.code, usbip_proto::OP_REP_IMPORT);
        assert_eq!(header.status, ST_NA);
        handle.join().unwrap();
    }
}
