//! Proxy transport: request-head framing and validated dialling.
use super::MAX_HEAD_BYTES;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// Per-address upstream connect timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One parsed request head plus any tunnel/body bytes already read.
pub(super) struct ParsedHead {
    pub(super) method: String,
    pub(super) target: String,
    /// Raw head bytes including the terminating CRLFCRLF (headers
    /// are forwarded byte-for-byte; only the request-target in the
    /// first line is rewritten for absolute-URI requests).
    pub(super) raw_head: Vec<u8>,
    pub(super) leftover: Vec<u8>,
}

/// Dial the first validated address that accepts (bounded attempts).
pub(super) async fn connect_validated(addrs: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let mut last_err: Option<std::io::Error> = None;
    for addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(e),
            Err(_) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "browser proxy: upstream connect timed out",
                ));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "browser proxy: no addresses",
        )
    }))
}

/// First index of `needle` in `haystack`.
pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Read one request head (up to and including CRLFCRLF, capped at
/// [`MAX_HEAD_BYTES`]). Bytes past the head (tunnel bytes or a
/// request body already in flight) are returned as `leftover`.
pub(super) async fn read_head(stream: &mut TcpStream) -> std::result::Result<ParsedHead, u16> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            let head_end = pos + 4;
            if head_end > MAX_HEAD_BYTES {
                return Err(400);
            }
            let leftover = buf.split_off(head_end);
            let raw_head = buf;
            let head_text = std::str::from_utf8(&raw_head).map_err(|_| 400u16)?;
            let request_line = head_text.split("\r\n").next().ok_or(400u16)?;
            let parts: Vec<&str> = request_line.split_whitespace().collect();
            if parts.len() != 3 || !parts[2].starts_with("HTTP/") {
                return Err(400);
            }
            return Ok(ParsedHead {
                method: parts[0].to_owned(),
                target: parts[1].to_owned(),
                raw_head,
                leftover,
            });
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(400);
        }
        let n = stream.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Rewrite only the request-target in the first line; every header
/// byte after it is preserved verbatim.
pub(super) fn rewrite_request_line(raw_head: &[u8], origin_form: &str) -> Vec<u8> {
    let Some(pos) = find_subslice(raw_head, b"\r\n") else {
        return raw_head.to_vec();
    };
    let first_line = &raw_head[..pos];
    let text = String::from_utf8_lossy(first_line);
    let mut parts = text.splitn(3, ' ');
    let (method, version) = (
        parts.next().unwrap_or_default(),
        text.rsplit(' ').next().unwrap_or_default(),
    );
    let mut out = format!("{method} {origin_form} {version}").into_bytes();
    out.extend_from_slice(&raw_head[pos..]);
    out
}

/// Request headers that must not travel past the proxy: the RFC 9110
/// §7.6.1 hop-by-hop set this proxy can meet, plus `Proxy-Connection`,
/// the legacy keep-alive hint browsers send to proxies.
const HOP_BY_HOP: [&str; 4] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
];

/// Head for a forwarded plain-HTTP request: origin-form target,
/// hop-by-hop headers removed and `Connection: close` set, so one
/// upstream connection carries exactly one request. Without this a
/// keep-alive client could send its next request — possibly for a
/// different host that was never checked — down the byte tunnel to
/// the first upstream, which could then answer as that other origin.
pub(super) fn forward_head(raw_head: &[u8], origin_form: &str) -> Vec<u8> {
    let rewritten = rewrite_request_line(raw_head, origin_form);
    let text = String::from_utf8_lossy(&rewritten);
    let head = text.strip_suffix("\r\n\r\n").unwrap_or(&text);
    let mut out = String::with_capacity(rewritten.len() + 20);
    for (index, line) in head.split("\r\n").enumerate() {
        if index > 0 {
            let name = line.split(':').next().unwrap_or_default();
            if HOP_BY_HOP.contains(&name.trim().to_ascii_lowercase().as_str()) {
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}
