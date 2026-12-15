//! Loopback static fixture server for browser bank tasks (T18).
//!
//! Serves the task's seed directory on `127.0.0.1` (ephemeral port)
//! so browser prompts can name a real URL. Requests are read-only
//! GETs of seed files; `..` escapes and absolute paths get 404 via
//! the same [`safe_join`] rule as rig-v2 checks. The server task is
//! aborted when the owning [`FixtureServer`] is dropped or stopped.

use crate::scenario::safe_join;
use std::io::{Read as _, Write as _};
use std::net::TcpListener as StdListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Running fixture server bound to `127.0.0.1:<ephemeral>`.
pub struct FixtureServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FixtureServer {
    /// Start serving `root` on `127.0.0.1:0`.
    ///
    /// # Errors
    /// Returns an error string if binding/listening fails.
    pub fn start(root: PathBuf) -> Result<Self, String> {
        let listener = StdListener::bind("127.0.0.1:0")
            .map_err(|e| format!("fixture server bind 127.0.0.1:0: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("fixture server local addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("fixture server nonblocking: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let root = root.clone();
                        std::thread::spawn(move || serve_conn(stream, &root));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
        })
    }

    /// URL for `rel` (a seed-relative path) on this server.
    #[must_use]
    pub fn url_for(&self, rel: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.addr.port(),
            rel.trim_start_matches('/')
        )
    }

    /// Exact server origin (`http://127.0.0.1:<port>`, no path) —
    /// the value browser bank tasks allowlist for this run.
    #[must_use]
    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    /// Stop the accept loop and join its thread.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_conn(mut stream: std::net::TcpStream, root: &Path) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_start_matches('/');
    let rel = if path.is_empty() { "index.html" } else { path };
    let Some(file) = safe_join(root, rel) else {
        respond(&mut stream, 404, "text/plain", b"not found\n");
        return;
    };
    // Percent-decoding is intentionally absent: bank fixtures use
    // plain ASCII file names, and an encoded name simply 404s.
    match std::fs::read(&file) {
        Ok(bytes) => respond(&mut stream, 200, content_type(&file), &bytes),
        Err(_) => respond(&mut stream, 404, "text/plain", b"not found\n"),
    }
}

fn respond(stream: &mut std::net::TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let reason = if code == 200 { "OK" } else { "Not Found" };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("css") => "text/css",
        Some("js") => "text/javascript",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}
