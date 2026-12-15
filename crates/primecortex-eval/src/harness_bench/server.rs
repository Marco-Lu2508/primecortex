//! Loopback static fixture server for browser bank tasks (T18;
//! declarative POST routes, delays and per-seed codes since T30).
//!
//! Serves the task's `site/` directory on `127.0.0.1` so browser
//! prompts can name a real URL. Requests are read-only GETs of
//! site files plus any POST handlers declared in
//! `site/routes.toml` (see [`super::routes`]); `..` escapes and
//! absolute paths get 404 via the same [`safe_join`] rule as
//! rig-v2 checks. The server task is aborted when the owning
//! [`FixtureServer`] is dropped or stopped. The same server code
//! backs the in-process runner and `primecortex bench
//! serve-fixtures`, so both bench arms see byte-identical sites.

use super::routes::{RoutesToml, parse_form_body, render_template};
use super::server_http::{content_type, read_body, read_head, respond};
use crate::scenario::safe_join;
use std::io::Read as _;
use std::net::TcpListener as StdListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cap on concurrent fixture-server connections (PROV-15).
const MAX_CONNECTIONS: usize = 32;

/// Cap on a served static file's size (PROV-15).
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Everything one server thread needs to answer a connection.
#[derive(Clone)]
struct ServerState {
    root: PathBuf,
    routes: Arc<RoutesToml>,
    /// Confirmation code this run issues (PROV-23).
    code: String,
}

/// Running fixture server bound to `127.0.0.1:<port>`.
pub struct FixtureServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    code: String,
}

impl FixtureServer {
    /// Start serving `root` on `127.0.0.1:0` (ephemeral port, seed
    /// 0, no declarative routes beyond any `routes.toml` present).
    ///
    /// # Errors
    /// Returns an error string if binding/listening fails or the
    /// site's `routes.toml` is invalid.
    pub fn start(root: PathBuf) -> Result<Self, String> {
        Self::start_with(root, 0, 0)
    }

    /// Start serving `root` on `127.0.0.1:<port>` (`0` = ephemeral)
    /// with per-seed confirmation codes derived from `seed`
    /// (manual/standalone parity path — see `routes::confirmation_code`).
    ///
    /// # Errors
    /// Returns an error string if binding/listening fails or the
    /// site's `routes.toml` is invalid.
    pub fn start_with(root: PathBuf, port: u16, seed: u64) -> Result<Self, String> {
        Self::start_inner(root, port, super::routes::confirmation_code(seed))
    }

    /// Start serving `root` with a fresh RANDOM confirmation code
    /// (PROV-23): the in-process runner path, where the code must
    /// be unknowable without the POST round-trip. Read it back via
    /// [`Self::confirmation_code`] for the scorer.
    ///
    /// # Errors
    /// Returns an error string if binding/listening fails or the
    /// site's `routes.toml` is invalid.
    pub fn start_with_random_code(root: PathBuf, port: u16) -> Result<Self, String> {
        Self::start_inner(root, port, super::routes::random_confirmation_code())
    }

    fn start_inner(root: PathBuf, port: u16, code: String) -> Result<Self, String> {
        let routes = RoutesToml::load(&root)?;
        let listener = StdListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("fixture server bind 127.0.0.1:{port}: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("fixture server local addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("fixture server nonblocking: {e}"))?;
        let state = ServerState {
            root,
            routes: Arc::new(routes),
            code: code.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        // PROV-15: bounded worker threads — an agent opening
        // hundreds of delayed connections cannot exhaust threads.
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                            active.fetch_sub(1, Ordering::SeqCst);
                            drop(stream);
                            continue;
                        }
                        let state = state.clone();
                        let active = Arc::clone(&active);
                        std::thread::spawn(move || {
                            serve_conn(stream, &state);
                            active.fetch_sub(1, Ordering::SeqCst);
                        });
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
            code,
        })
    }

    /// The confirmation code this run issues on `{code}` template
    /// substitution (PROV-23): the runner records it for its scorer.
    #[must_use]
    pub fn confirmation_code(&self) -> &str {
        &self.code
    }

    /// URL for `rel` (a site-relative path) on this server.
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

fn serve_conn(mut stream: std::net::TcpStream, state: &ServerState) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut buf = [0u8; 8192];
    let Some((head, buffered)) = read_head(&mut stream, &mut buf) else {
        return;
    };
    // Declarative delays apply before any response (T30 delayed
    // content tasks): the agent must wait for the page.
    if let Some(delay) = state
        .routes
        .delay_for(&format!("/{}", head.path))
        .or_else(|| state.routes.delay_for(&head.path))
    {
        std::thread::sleep(delay);
    }
    // PROV-15: bounded request body — an endless POST is refused
    // up front instead of buffering the client-supplied length.
    // The declared body is drained-and-discarded (memory-bounded,
    // 10s overall deadline) before responding, so the client sees
    // the 413 instead of a reset.
    if head.content_length > super::server_http::MAX_REQUEST_BODY_BYTES {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut remaining = head.content_length.saturating_sub(buffered.len());
        let mut sink = [0u8; 8192];
        while remaining > 0 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = stream.set_read_timeout(Some(left));
            match stream.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(n) => remaining = remaining.saturating_sub(n),
            }
        }
        respond(
            &mut stream,
            413,
            "text/plain",
            b"request body too large\n",
        );
        return;
    }
    let body = if head.content_length > 0 {
        read_body(&mut stream, buffered, head.content_length)
    } else {
        Vec::new()
    };
    if let Some(route) = state
        .routes
        .route_for(&head.method, &format!("/{}", head.path))
        .or_else(|| state.routes.route_for(&head.method, &head.path))
    {
        serve_route(&mut stream, state, route, &body);
        return;
    }
    if head.method.eq_ignore_ascii_case("POST") {
        respond(&mut stream, 404, "text/plain", b"not found\n");
        return;
    }
    let rel = if head.path.is_empty() {
        "index.html"
    } else {
        head.path.as_str()
    };
    let Some(file) = safe_join(&state.root, rel) else {
        respond(&mut stream, 404, "text/plain", b"not found\n");
        return;
    };
    // Percent-decoding is intentionally absent: bank fixtures use
    // plain ASCII file names, and an encoded name simply 404s.
    // PROV-15: size-capped static file responses.
    match std::fs::metadata(&file) {
        Ok(md) if md.is_file() && md.len() <= MAX_FILE_BYTES => {
            match std::fs::read(&file) {
                Ok(bytes) => respond(&mut stream, 200, content_type(&file), &bytes),
                Err(_) => respond(&mut stream, 404, "text/plain", b"not found\n"),
            }
        }
        Ok(md) if md.is_file() => {
            respond(&mut stream, 413, "text/plain", b"file too large\n");
        }
        _ => respond(&mut stream, 404, "text/plain", b"not found\n"),
    }
}

/// Answer one declarative POST route: every required field must be
/// present and non-empty (else 400 naming the missing field), then
/// the response template renders with the per-seed code.
fn serve_route(
    stream: &mut std::net::TcpStream,
    state: &ServerState,
    route: &super::routes::FixtureRoute,
    body: &[u8],
) {
    let fields = parse_form_body(&String::from_utf8_lossy(body));
    for required in &route.required {
        let ok = fields.get(required).is_some_and(|v| !v.trim().is_empty());
        if !ok {
            let msg = format!("missing required field: {required}\n");
            respond(stream, 400, "text/plain", msg.as_bytes());
            return;
        }
    }
    let rendered = render_template(&route.response, &fields, &state.code);
    let status = if route.status == 0 { 200 } else { route.status };
    respond(
        stream,
        status,
        "text/html; charset=utf-8",
        rendered.as_bytes(),
    );
}

/// Start the fixture server for one bank task and return it with
/// the entry-page URL (the first `.html` under `site/`, mirroring
/// the runner's `__BENCH_URL__` substitution). Shared by the
/// in-process runner path and `primecortex bench serve-fixtures`
/// so both arms serve byte-identical sites (T30).
///
/// # Errors
/// Unknown task id, a task without a `site` dir, or a bind /
/// `routes.toml` failure.
pub fn serve_task_fixtures(
    bank: &super::bank::HarnessBank,
    task_id: &str,
    port: u16,
    seed: u64,
) -> Result<(FixtureServer, String), String> {
    let task = bank
        .tasks
        .iter()
        .find(|t| t.id == task_id)
        .ok_or_else(|| format!("serve-fixtures: no task {task_id:?} in bank"))?;
    if !task.site_path.is_dir() {
        return Err(format!(
            "serve-fixtures: task {task_id:?} has no site dir {}",
            task.site_path.display()
        ));
    }
    let server = FixtureServer::start_with(task.site_path.clone(), port, seed)?;
    let page =
        super::support::first_html_rel(&task.site_path).unwrap_or_else(|| "index.html".to_owned());
    let url = server.url_for(&page);
    Ok((server, url))
}
