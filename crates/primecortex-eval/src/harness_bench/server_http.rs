//! HTTP reading/writing helpers for the fixture server (split
//! out of `server.rs`, T30): request-head parsing, body reads and
//! response writing over a loopback `TcpStream`.

use std::io::{Read as _, Write as _};
use std::path::Path;

/// Largest accepted request body (PROV-15).
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// Overall head-read deadline (PROV-15): the socket timeout is
/// re-armed to the REMAINING budget per chunk, so a slow drip
/// cannot reset the clock forever.
const HEAD_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Parsed request head: method, path (query stripped), body length.
pub(crate) struct RequestHead {
    /// HTTP method (uppercase as sent).
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) content_length: usize,
}

/// Read the request head (up to the blank line), returning the
/// head and any body bytes already buffered past it.
pub(crate) fn read_head(
    stream: &mut std::net::TcpStream,
    buf: &mut [u8],
) -> Option<(RequestHead, Vec<u8>)> {
    let mut data: Vec<u8> = Vec::new();
    let deadline = std::time::Instant::now() + HEAD_READ_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let n = stream.read(buf).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(end) = find_header_end(&data) {
            let head_text = String::from_utf8_lossy(&data[..end]).into_owned();
            let mut lines = head_text.lines();
            let first = lines.next().unwrap_or_default();
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_owned();
            let raw_path = parts.next().unwrap_or("/");
            let path = raw_path
                .split('?')
                .next()
                .unwrap_or("/")
                .trim_start_matches('/')
                .to_owned();
            let content_length = lines
                .filter_map(|l| l.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = end + header_terminator_len(&data[end..]);
            let buffered = data[body_start.min(data.len())..].to_vec();
            return Some((
                RequestHead {
                    method,
                    path,
                    content_length,
                },
                buffered,
            ));
        }
        if data.len() > 64 * 1024 {
            return None;
        }
    }
}

fn find_header_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn header_terminator_len(rest: &[u8]) -> usize {
    if rest.starts_with(b"\r\n\r\n") { 4 } else { 2 }
}

/// Read the remainder of a `content_length` body past `buffered`.
pub(crate) fn read_body(
    stream: &mut std::net::TcpStream,
    buffered: Vec<u8>,
    content_length: usize,
) -> Vec<u8> {
    let mut body = buffered;
    let mut buf = [0u8; 8192];
    // PROV-15: never buffer past the cap, whatever the header said.
    let target = content_length.min(MAX_REQUEST_BODY_BYTES);
    while body.len() < target {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(target);
    body
}

pub(crate) fn respond(stream: &mut std::net::TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Fixture",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

pub(crate) fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("css") => "text/css",
        Some("js") => "text/javascript",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("toml") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
