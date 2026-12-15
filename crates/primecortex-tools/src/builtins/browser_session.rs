//! Persistent, ultra-fast pure-Rust CDP browser sessions (`browser.open`,
//! `browser.goto`, `browser.snapshot`, `browser.act`, `browser.eval`, `browser.close`).
//!
//! Zero Playwright, zero Node.js: speaks Chrome DevTools Protocol directly over
//! `tokio-tungstenite` WebSockets to a locally configured Chromium binary
//! (`PRIMECORTEX_CHROMIUM`, or auto-detected `chromium`/`google-chrome`).
//!
//! Key upgrades over stateless `browser.fetch`/`click`:
//! - **Stateful sessions** keyed by agent `session_id`: cookies, logins, tabs,
//!   and optional persistent `profile_dir` survive across turns.
//! - **Stealth CDP init script** (`Page.addScriptToEvaluateOnNewDocument`):
//!   masks `navigator.webdriver`, sets realistic `navigator.languages`/`plugins`,
//!   and normalizes headless automation fingerprints.
//! - **Compact Accessibility-Tree snapshot with `@e1`, `@e2` refs**:
//!   `browser.snapshot` returns a clean list of interactive elements with refs
//!   that `browser.act` can click or type directly without brittle CSS selectors.

use super::browser_cdp::{
    chromium_argv, chromium_env, discover_page, ephemeral_profile_dir, extract_rendered_text,
    free_port,
};
use super::path::{
    optional_bool, optional_string, optional_usize, required_string, resolve_confined,
};
use super::web_http::{guard_url, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

type CdpWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Stealth initialization script injected before page scripts via CDP.
/// Note: we deliberately avoid clobbering native Chrome properties when real
/// `google-chrome-stable` is running — only mask `navigator.webdriver` cleanly.
pub const STEALTH_INIT_SCRIPT: &str = r#"
(() => {
  try {
    Object.defineProperty(navigator, 'webdriver', { get: () => undefined });
    if (!window.chrome) { window.chrome = { runtime: {}, app: {} }; }
    const origQuery = window.navigator.permissions?.query;
    if (origQuery) {
      window.navigator.permissions.query = (p) =>
        p.name === 'notifications'
          ? Promise.resolve({ state: Notification.permission })
          : origQuery.call(window.navigator.permissions, p);
    }
  } catch (_) {}
})();
"#;

/// Build a matching, authentic User-Agent + Sec-CH-UA metadata directly from
/// the running Chromium's own `Browser.getVersion` so TLS, V8, User-Agent,
/// and Client Hints NEVER mismatch (eliminates Cloudflare/Google bot checks).
async fn apply_authentic_browser_identity(s: &mut BrowserSession) {
    let ver = s
        .cdp("Browser.getVersion", serde_json::json!({}))
        .await
        .ok();
    let raw_ua = ver
        .as_ref()
        .and_then(|v| v.get("userAgent"))
        .and_then(|v| v.as_str())
        .unwrap_or("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36");
    let clean_ua = raw_ua.replace("HeadlessChrome/", "Chrome/");
    let product = ver
        .as_ref()
        .and_then(|v| v.get("product"))
        .and_then(|v| v.as_str())
        .unwrap_or("Chrome/136.0.0.0");
    let full_ver = product.rsplit('/').next().unwrap_or("136.0.0.0").to_owned();
    let major = full_ver.split('.').next().unwrap_or("136").to_owned();
    let _ = s
        .cdp(
            "Emulation.setUserAgentOverride",
            serde_json::json!({
                "userAgent": clean_ua,
                "acceptLanguage": "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7",
                "platform": "Linux x86_64",
                "userAgentMetadata": {
                    "brands": [
                        { "brand": "Chromium", "version": major },
                        { "brand": "Google Chrome", "version": major },
                        { "brand": "Not_A Brand", "version": "24" }
                    ],
                    "fullVersionList": [
                        { "brand": "Chromium", "version": full_ver },
                        { "brand": "Google Chrome", "version": full_ver },
                        { "brand": "Not_A Brand", "version": "24.0.0.0" }
                    ],
                    "fullVersion": full_ver,
                    "platform": "Linux",
                    "platformVersion": "6.8.0",
                    "architecture": "x86",
                    "model": "",
                    "mobile": false,
                    "bitness": "64",
                    "wow64": false
                }
            }),
        )
        .await;
    let _ = s
        .cdp(
            "Emulation.setEmulatedMedia",
            serde_json::json!({
                "features": [{ "name": "prefers-color-scheme", "value": "dark" }]
            }),
        )
        .await;
}

/// Public summary of a live browser session (shared across agent tools and web UI).
#[derive(Debug, Clone, serde::Serialize)]
pub struct BrowserSessionInfo {
    pub id: String,
    pub owner: String,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub persistent_profile: bool,
}

/// Live viewport JPEG frame + metadata streamed to the Web UI.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BrowserFrame {
    pub jpeg_base64: String,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

/// Summary of one open Chromium tab inside a shared browser session.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BrowserTabInfo {
    pub target_id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

/// Interactive Accessibility-Tree element reference returned by `browser.snapshot`.
#[derive(Debug, Clone)]
pub struct AxRef {
    pub ref_id: String,
    pub role: String,
    pub name: String,
    pub backend_node_id: i64,
}

/// Live cursor event streamed to the Web UI so the user sees the agent's mouse move & click.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BrowserCursorEvent {
    pub x: f64,
    pub y: f64,
    pub action: String,
    pub label: String,
    pub ts_ms: u64,
}

/// One live compositor screencast frame pushed by Chromium (`Page.screencastFrame`).
#[derive(Debug, Clone)]
pub struct BrowserScreencastPacket {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
}

/// Live page metadata pushed when URL, title, or viewport changes.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BrowserPageMeta {
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

/// Captured live browser console/exception/network diagnostic event.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BrowserDiagnosticEntry {
    pub kind: String,  // "console" | "exception" | "network"
    pub level: String, // "error" | "warning" | "log" | "http_error"
    pub text: String,
    pub ts_ms: u64,
}

const MAX_BROWSER_DIAGNOSTICS: usize = 60;

fn push_diagnostic(
    buf: &Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
    kind: &str,
    level: &str,
    text: String,
) {
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    if let Ok(mut q) = buf.lock() {
        while q.len() >= MAX_BROWSER_DIAGNOSTICS {
            q.pop_front();
        }
        q.push_back(BrowserDiagnosticEntry {
            kind: kind.to_owned(),
            level: level.to_owned(),
            text: text.chars().take(260).collect(),
            ts_ms,
        });
    }
}

/// Non-blocking, split-socket CDP actor:
/// - `fire()` dispatches input events (`Input.dispatchMouseEvent/KeyEvent/insertText`)
///   in <1 ms with zero mutex contention and strict FIFO ordering.
/// - `call()` runs request/response CDP methods concurrently without blocking input.
/// - Background reader immediately ACKs `Page.screencastFrame` and pushes raw JPEG
///   bytes into the session's `watch` channel (30–60 FPS, zero backlog).
struct CdpConn {
    out_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>>,
    next_id: Arc<AtomicU64>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl CdpConn {
    fn spawn(
        ws: CdpWs,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private: bool,
    ) -> Arc<Self> {
        let (mut ws_sink, mut ws_stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let write_task = tokio::spawn(async move {
            while let Some(txt) = out_rx.recv().await {
                if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
        });

        let pending_rd = Arc::clone(&pending);
        let ack_tx = out_tx.clone();
        let next_id = Arc::new(AtomicU64::new(1));
        let ack_next_id = Arc::clone(&next_id);
        let read_task = tokio::spawn(async move {
            let mut seq: u64 = 0;
            while let Some(Ok(msg)) = ws_stream.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    let tx = pending_rd.lock().ok().and_then(|mut map| map.remove(&id));
                    if let Some(tx) = tx {
                        if let Some(err) = val.get("error") {
                            let _ = tx.send(Err(PrimeCortexError::Tool(format!(
                                "browser cdp error: {err}"
                            ))));
                        } else {
                            let _ = tx.send(Ok(val
                                .get("result")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}))));
                        }
                    }
                    continue;
                }
                match val.get("method").and_then(|v| v.as_str()) {
                    Some("Page.screencastFrame") => {
                        let Some(params) = val.get("params") else {
                            continue;
                        };
                        if let Some(sid) = params.get("sessionId").and_then(|v| v.as_u64()) {
                            // ACK immediately with a valid 32-bit CDP id so Chromium renders at full 60 FPS.
                            let ack_id = ack_next_id.fetch_add(1, Ordering::Relaxed);
                            let ack = serde_json::json!({
                                "id": ack_id,
                                "method": "Page.screencastFrameAck",
                                "params": { "sessionId": sid }
                            });
                            let _ = ack_tx.send(ack.to_string());
                        }
                        if let Some(b64) = params.get("data").and_then(|v| v.as_str())
                            && let Ok(jpeg) = decode_base64_std(b64)
                        {
                            seq = seq.wrapping_add(1);
                            let meta = params.get("metadata");
                            let cur_meta = meta_tx.borrow().clone();
                            let w = meta
                                .and_then(|m| m.get("deviceWidth"))
                                .and_then(|v| v.as_f64())
                                .map(|f| f.max(1.0) as u32)
                                .unwrap_or(cur_meta.width.max(1));
                            let h = meta
                                .and_then(|m| m.get("deviceHeight"))
                                .and_then(|v| v.as_f64())
                                .map(|f| f.max(1.0) as u32)
                                .unwrap_or(cur_meta.height.max(1));
                            let _ = frame_tx.send(Some(Arc::new(BrowserScreencastPacket {
                                jpeg,
                                width: w,
                                height: h,
                                seq,
                            })));
                        }
                    }
                    Some("Fetch.requestPaused") => {
                        // SSRF interception: every request (redirects and
                        // subresources included) is decided by the pure
                        // guard verdict before Chromium proceeds.
                        let Some(params) = val.get("params") else {
                            continue;
                        };
                        let Some(request_id) =
                            params.get("requestId").and_then(|v| v.as_str())
                        else {
                            continue;
                        };
                        let url = params
                            .pointer("/request/url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let verdict = super::browser_guard::fetch_verdict_with(
                            url,
                            allow_private,
                        );
                        let reply_id = ack_next_id.fetch_add(1, Ordering::Relaxed);
                        let reply = match verdict {
                            super::browser_guard::FetchVerdict::Allow => {
                                serde_json::json!({
                                    "id": reply_id,
                                    "method": "Fetch.continueRequest",
                                    "params": { "requestId": request_id }
                                })
                            }
                            super::browser_guard::FetchVerdict::Block => {
                                serde_json::json!({
                                    "id": reply_id,
                                    "method": "Fetch.failRequest",
                                    "params": {
                                        "requestId": request_id,
                                        "errorReason": "Aborted"
                                    }
                                })
                            }
                        };
                        let _ = ack_tx.send(reply.to_string());
                    }
                    Some("Page.frameNavigated") => {
                        if let Some(frame) = val.get("params").and_then(|p| p.get("frame"))
                            && frame.get("parentId").is_none()
                            && let Some(url) = frame.get("url").and_then(|v| v.as_str())
                        {
                            meta_tx.send_modify(|m| {
                                m.url = url.to_owned();
                            });
                        }
                    }
                    Some("Page.navigatedWithinDocument") => {
                        if let Some(url) = val
                            .get("params")
                            .and_then(|p| p.get("url"))
                            .and_then(|v| v.as_str())
                        {
                            meta_tx.send_modify(|m| {
                                m.url = url.to_owned();
                            });
                        }
                    }
                    Some("Runtime.consoleAPICalled") => {
                        if let Some(params) = val.get("params") {
                            let ctype =
                                params.get("type").and_then(|v| v.as_str()).unwrap_or("log");
                            if matches!(ctype, "error" | "warning" | "assert" | "log" | "info") {
                                let parts: Vec<String> = params
                                    .get("args")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|a| {
                                                a.get("value")
                                                    .map(|v| {
                                                        v.as_str()
                                                            .map(ToOwned::to_owned)
                                                            .unwrap_or_else(|| v.to_string())
                                                    })
                                                    .or_else(|| {
                                                        a.get("description")
                                                            .and_then(|v| v.as_str())
                                                            .map(ToOwned::to_owned)
                                                    })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let msg = parts.join(" ");
                                if !msg.trim().is_empty() {
                                    let lvl = if ctype == "assert" { "error" } else { ctype };
                                    push_diagnostic(&diagnostics, "console", lvl, msg);
                                }
                            }
                        }
                    }
                    Some("Runtime.exceptionThrown") => {
                        if let Some(details) = val.pointer("/params/exceptionDetails") {
                            let text = details
                                .pointer("/exception/description")
                                .and_then(|v| v.as_str())
                                .or_else(|| details.get("text").and_then(|v| v.as_str()))
                                .unwrap_or("uncaught exception");
                            let line = details
                                .get("lineNumber")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            push_diagnostic(
                                &diagnostics,
                                "exception",
                                "error",
                                format!("line {line}: {text}"),
                            );
                        }
                    }
                    Some("Network.loadingFailed") => {
                        if let Some(params) = val.get("params") {
                            let cancelled = params
                                .get("canceled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if !cancelled {
                                let err = params
                                    .get("errorText")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("load failed");
                                let rtype = params
                                    .get("type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Resource");
                                push_diagnostic(
                                    &diagnostics,
                                    "network",
                                    "error",
                                    format!("{rtype} failed: {err}"),
                                );
                            }
                        }
                    }
                    Some("Network.responseReceived") => {
                        if let Some(resp) = val.pointer("/params/response")
                            && let Some(status) = resp.get("status").and_then(|v| v.as_u64())
                            && status >= 400
                        {
                            let url = resp.get("url").and_then(|v| v.as_str()).unwrap_or("");
                            let lvl = if status >= 500 { "error" } else { "http_error" };
                            push_diagnostic(
                                &diagnostics,
                                "network",
                                lvl,
                                format!("HTTP {status} {url}"),
                            );
                        }
                    }
                    _ => {}
                }
            }
            if let Ok(mut map) = pending_rd.lock() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(PrimeCortexError::Tool(
                        "browser cdp socket closed".into(),
                    )));
                }
            }
        });

        Arc::new(Self {
            out_tx,
            pending,
            next_id,
            tasks: [write_task, read_task],
        })
    }

    /// Fire-and-forget CDP command (used for <1ms mouse/keyboard/scroll input).
    fn fire(&self, method: &str, params: serde_json::Value) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = serde_json::json!({ "id": id, "method": method, "params": params });
        self.out_tx
            .send(req.to_string())
            .map_err(|_| PrimeCortexError::Tool(format!("browser cdp closed sending {method}")))
    }

    /// Request/response CDP call (concurrent-safe, never blocks fire-and-forget inputs).
    async fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| PrimeCortexError::Tool("browser cdp pending lock poisoned".into()))?;
            map.insert(id, tx);
        }
        let req = serde_json::json!({ "id": id, "method": method, "params": params });
        if self.out_tx.send(req.to_string()).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(PrimeCortexError::Tool(format!(
                "browser cdp send {method}: socket closed"
            )));
        }
        match tokio::time::timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(PrimeCortexError::Tool(format!(
                "browser cdp {method}: response dropped"
            ))),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(PrimeCortexError::Tool(format!(
                    "browser cdp timeout waiting for {method}"
                )))
            }
        }
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.tasks[0].abort();
        self.tasks[1].abort();
    }
}

pub(crate) struct BrowserSession {
    owner: String,
    child: Child,
    conn: Arc<CdpConn>,
    pub(crate) debug_port: u16,
    pub(crate) active_target_id: String,
    ephemeral_dir: Option<PathBuf>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    dpr: f64,
    pub(crate) cursor_x: f64,
    pub(crate) cursor_y: f64,
    refs: HashMap<String, AxRef>,
    pub(crate) last_ax_snapshot: Option<super::browser_cua::AxTreeSnapshot>,
    pub(crate) last_screenshot_hash: Option<u64>,
    pub(crate) diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
    pub(crate) diagnostics_seen_ts: u64,
    pub(crate) agent_created_tabs: std::collections::HashSet<String>,
    pub(crate) kept_tabs: std::collections::HashSet<String>,
    /// Per-session SSRF policy for the Fetch interceptor: `false` in
    /// production; `true` only for the loopback-fixture test seam of
    /// `browser.fetch`. Carried onto every tab attach of this session.
    pub(crate) allow_private_fetch: bool,
    cursor_tx: tokio::sync::broadcast::Sender<BrowserCursorEvent>,
    frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
    meta_tx: watch::Sender<BrowserPageMeta>,
}

impl BrowserSession {
    pub(crate) fn emit_cursor(&self, x: f64, y: f64, action: &str, label: &str) {
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        let _ = self.cursor_tx.send(BrowserCursorEvent {
            x,
            y,
            action: action.to_owned(),
            label: label.to_owned(),
            ts_ms,
        });
    }

    pub(crate) async fn cdp(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.conn.call(method, params).await
    }

    /// Enable CDP Fetch interception on this tab: every request is
    /// paused and decided by `browser_guard::fetch_verdict` in the
    /// reader task. Call right after `Network.enable`, on the initial
    /// attach and on every newly attached tab.
    pub(crate) async fn enable_fetch_guard(&mut self) {
        let _ = self
            .cdp(
                "Fetch.enable",
                serde_json::json!({ "patterns": [{ "urlPattern": "*" }] }),
            )
            .await;
    }

    async fn start_screencast(&self) {
        let max_w = ((f64::from(self.width) * self.dpr).round() as u32).clamp(360, 2560);
        let max_h = ((f64::from(self.height) * self.dpr).round() as u32).clamp(300, 1600);
        let _ = self.conn.fire("Page.stopScreencast", serde_json::json!({}));
        let _ = self.conn.fire(
            "Page.startScreencast",
            serde_json::json!({
                "format": "jpeg",
                "quality": 82,
                "maxWidth": max_w,
                "maxHeight": max_h,
                "everyNthFrame": 1
            }),
        );
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(dir) = self.ephemeral_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static BROWSER_SESSIONS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>>> =
    OnceLock::new();

fn sessions_table() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>> {
    BROWSER_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn find_chromium_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("PRIMECORTEX_CHROMIUM")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path.trim()));
    }
    for candidate in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/google-chrome",
    ] {
        if PathBuf::from(candidate).is_file() {
            return Ok(PathBuf::from(candidate));
        }
        if let Ok(out) = Command::new("which").arg(candidate).output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !p.is_empty() {
                return Ok(PathBuf::from(p));
            }
        }
    }
    Err(PrimeCortexError::Unsupported(
        "No Chromium binary found. Set PRIMECORTEX_CHROMIUM=/path/to/chromium.".into(),
    ))
}

fn session_key(ctx: &ToolContext, args: &serde_json::Value) -> String {
    optional_string(args, "session")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.session_id.clone())
}

fn get_owned_session(
    ctx: &ToolContext,
    key: &str,
) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    // Allow seamless human -> agent hand-off: if the agent's own session id isn't open,
    // fall back to the shared human-authenticated browser session ("shared") or any single active session.
    let found = table.get(key).or_else(|| table.get("shared")).or_else(|| {
        if table.len() == 1 {
            table.values().next()
        } else {
            None
        }
    });
    let Some(s) = found else {
        return Err(PrimeCortexError::NotFound(format!(
            "browser session {key:?} not found (open one via browser.open or Workspace -> Live Browser)"
        )));
    };
    let s_clone = Arc::clone(s);
    drop(table);
    let _ = ctx;
    Ok(s_clone)
}

/// Check if a local Chromium/Chrome binary is available for Live Browser sessions.
#[must_use]
pub fn web_browser_available() -> Option<String> {
    find_chromium_binary()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Reclaim any orphaned Chromium/Chrome processes still holding the same persistent
/// `--user-data-dir` (e.g. left over from a prior server restart/crash) and remove stale
/// `Singleton*` lock files. Without this, a second Chrome instance sharing the profile
/// deadlocks `StorageService` / `CacheStorage` (`caches.open()` hangs forever, leaving
/// PWAs like learning platforms or web apps stuck on a blank white screen).
async fn reclaim_stale_profile_locks(profile_dir: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        let needle = format!("--user-data-dir={}", profile_dir.to_string_lossy());
        let my_pid = std::process::id();
        let mut stale_pids: Vec<u32> = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == my_pid {
                    continue;
                }
                let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
                    continue;
                };
                let args: Vec<String> = raw
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();
                let is_chrome = args.first().is_some_and(|bin| {
                    let lower = bin.to_ascii_lowercase();
                    lower.contains("chrome") || lower.contains("chromium")
                });
                if is_chrome && args.iter().any(|a| a == &needle) {
                    stale_pids.push(pid);
                }
            }
        }
        if !stale_pids.is_empty() {
            for pid in &stale_pids {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            tokio::time::sleep(Duration::from_millis(450)).await;
            for pid in &stale_pids {
                if std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let p = profile_dir.join(lock_name);
        if p.exists() || p.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Ensure an X11 virtual display (`Xvfb`) is available so the shared live browser runs
/// REAL non-headless desktop Chrome (native desktop rendering: 100% crisp SVG icons,
/// zero `--headless=new` Blink compositor regressions, and far fewer bot flags).
/// Falls back cleanly to `None` (`--headless=new`) when neither `DISPLAY` nor `Xvfb` exists.
async fn ensure_x11_display() -> Option<String> {
    #[cfg(unix)]
    {
        if let Ok(d) = std::env::var("DISPLAY") {
            let trimmed = d.trim();
            if let Some(num) = trimmed.strip_prefix(':').and_then(|s| s.split('.').next())
                && !num.is_empty()
                && std::path::Path::new(&format!("/tmp/.X11-unix/X{num}")).exists()
            {
                return Some(trimmed.to_owned());
            }
        }
        if std::path::Path::new("/tmp/.X11-unix/X99").exists() {
            return Some(":99".to_owned());
        }
        if std::process::Command::new("Xvfb")
            .args([":99", "-screen", "0", "1920x1080x24", "-nolisten", "tcp"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            for _ in 0..30 {
                if std::path::Path::new("/tmp/.X11-unix/X99").exists() {
                    return Some(":99".to_owned());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    None
}

/// List all live browser sessions (both human web UI and agent-opened sessions).
pub async fn web_browser_list() -> Vec<BrowserSessionInfo> {
    let entries: Vec<(String, Arc<tokio::sync::Mutex<BrowserSession>>)> = {
        let Ok(table) = sessions_table().lock() else {
            return Vec::new();
        };
        table
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    let mut out = Vec::with_capacity(entries.len());
    for (id, arc) in entries {
        let mut s = arc.lock().await;
        let url = eval_string(&mut s, "location.href")
            .await
            .unwrap_or_default();
        let title = eval_string(&mut s, "document.title")
            .await
            .unwrap_or_default();
        out.push(BrowserSessionInfo {
            id,
            owner: s.owner.clone(),
            url,
            title,
            width: s.width,
            height: s.height,
            persistent_profile: s.ephemeral_dir.is_none(),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Open (or reuse) a shared Human + Agent stealth Chromium session from the Web UI.
/// Uses a persistent `profile_dir` so logins, cookies, and sessions survive restarts.
pub async fn web_browser_open(
    id: &str,
    initial_url: Option<&str>,
    profile_dir: Option<&std::path::Path>,
    width: u32,
    height: u32,
) -> Result<BrowserSessionInfo> {
    let w = width.clamp(640, 1920);
    let h = height.clamp(480, 1200);
    if let Some(existing) = {
        sessions_table()
            .lock()
            .ok()
            .and_then(|t| t.get(id).cloned())
    } {
        let mut s = existing.lock().await;
        if let Some(u) = initial_url.map(str::trim).filter(|u| !u.is_empty()) {
            let _ = s
                .cdp("Page.navigate", serde_json::json!({ "url": u }))
                .await;
        }
        let url = eval_string(&mut s, "location.href")
            .await
            .unwrap_or_default();
        let title = eval_string(&mut s, "document.title")
            .await
            .unwrap_or_default();
        return Ok(BrowserSessionInfo {
            id: id.to_owned(),
            owner: s.owner.clone(),
            url,
            title,
            width: s.width,
            height: s.height,
            persistent_profile: s.ephemeral_dir.is_none(),
        });
    }

    let chromium = find_chromium_binary()?;
    let port = free_port().await?;
    let (profile_path, ephemeral_dir) = if let Some(dir) = profile_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| PrimeCortexError::Tool(format!("browser mkdir profile: {e}")))?;
        (dir.to_path_buf(), None)
    } else {
        let dir = std::env::temp_dir().join(format!(
            "primecortex-web-browser-{}-{port}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| PrimeCortexError::Tool(format!("browser mkdir temp profile: {e}")))?;
        (dir.clone(), Some(dir))
    };

    let x11_display = ensure_x11_display().await;
    let profile_path = std::fs::canonicalize(&profile_path).unwrap_or(profile_path);
    if ephemeral_dir.is_none() {
        reclaim_stale_profile_locks(&profile_path).await;
    }
    let chromium_str = chromium.to_string_lossy().into_owned();
    let mut argv = chromium_argv(&chromium_str, port, &profile_path);
    let tail_url = argv.pop();
    if x11_display.is_some() {
        // Real non-headless desktop Chrome on Xvfb/X11 — eliminates Chrome 159 headless SVG
        // icon drops (YouTube icons, sidebar, avatars, 3-dot menus) & headless bot flags.
        argv.retain(|a| a != "--headless=new" && a != "--headless");
        argv.push("--window-position=0,0".to_owned());
    }
    argv.push("--disable-blink-features=AutomationControlled".to_owned());
    argv.push("--no-first-run".to_owned());
    argv.push("--no-default-browser-check".to_owned());
    argv.push("--disable-infobars".to_owned());
    argv.push("--lang=de-DE".to_owned());
    argv.push(format!("--window-size={w},{h}"));
    if let Some(u) = tail_url {
        argv.push(u);
    }

    let mut cmd = Command::new(&chromium);
    // Clean up any stale Chromium profile locks left behind by a prior server crash/restart.
    for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let _ = std::fs::remove_file(profile_path.join(lock_name));
    }
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile_path))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ref disp) = x11_display {
        cmd.env("DISPLAY", disp);
    }
    let child = cmd.spawn().map_err(|e| {
        PrimeCortexError::Tool(format!(
            "live browser failed to spawn {}: {e}",
            chromium.display()
        ))
    })?;

    let ws_url = discover_page(port, Duration::from_secs(12)).await?;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("live browser ws connect: {e}")))?;

    let initial_target_id = ws_url.rsplit('/').next().unwrap_or_default().to_owned();
    let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: initial_url.unwrap_or("https://www.google.com").to_owned(),
        title: String::new(),
        width: w,
        height: h,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let conn = CdpConn::spawn(
        ws,
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        false,
    );
    let mut sess = BrowserSession {
        owner: "shared".to_owned(),
        child,
        conn,
        debug_port: port,
        active_target_id: initial_target_id,
        ephemeral_dir,
        width: w,
        height: h,
        dpr: 1.5,
        cursor_x: f64::from(w) / 2.0,
        cursor_y: f64::from(h) / 2.0,
        refs: HashMap::new(),
        last_ax_snapshot: None,
        last_screenshot_hash: None,
        diagnostics,
        diagnostics_seen_ts: 0,
        agent_created_tabs: std::collections::HashSet::new(),
        kept_tabs: std::collections::HashSet::new(),
        allow_private_fetch: false,
        cursor_tx,
        frame_tx,
        meta_tx,
    };
    let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Network.enable", serde_json::json!({})).await;
    sess.enable_fetch_guard().await;
    let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
    let _ = sess
        .cdp("Accessibility.enable", serde_json::json!({}))
        .await;
    let _ = sess
        .cdp(
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({
                "width": w,
                "height": h,
                "deviceScaleFactor": sess.dpr,
                "mobile": false
            }),
        )
        .await;
    apply_authentic_browser_identity(&mut sess).await;
    let _ = sess
        .cdp(
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({ "source": STEALTH_INIT_SCRIPT }),
        )
        .await;

    let start_url = initial_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://www.google.com");
    let _ = sess
        .cdp("Page.navigate", serde_json::json!({ "url": start_url }))
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    let url = eval_string(&mut sess, "location.href")
        .await
        .unwrap_or_else(|| start_url.to_owned());
    let title = eval_string(&mut sess, "document.title")
        .await
        .unwrap_or_default();
    sess.meta_tx.send_modify(|m| {
        m.url = url.clone();
        m.title = title.clone();
        m.width = w;
        m.height = h;
    });
    sess.start_screencast().await;
    let info = BrowserSessionInfo {
        id: id.to_owned(),
        owner: "shared".to_owned(),
        url,
        title,
        width: w,
        height: h,
        persistent_profile: sess.ephemeral_dir.is_none(),
    };
    if let Ok(mut table) = sessions_table().lock() {
        table.insert(id.to_owned(), Arc::new(tokio::sync::Mutex::new(sess)));
    }
    Ok(info)
}

/// Ephemeral one-shot render on the session core (`browser.fetch`):
/// spawn Chromium with a scrubbed env + ephemeral profile, attach a
/// `BrowserSession`, navigate with Fetch SSRF interception active,
/// extract `innerText` + title, then reap the process and profile
/// (via `BrowserSession` drop). Returns `(title, text)`.
pub(crate) async fn fetch_rendered_via_session(
    binary: &str,
    target: &str,
    allow_private: bool,
    budget: Duration,
) -> Result<(Option<String>, String)> {
    let port = free_port().await?;
    let profile_dir = ephemeral_profile_dir();
    std::fs::create_dir_all(&profile_dir).map_err(|e| {
        PrimeCortexError::Tool(format!("browser.fetch: create ephemeral profile: {e}"))
    })?;
    let argv = chromium_argv(binary, port, &profile_dir);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| {
        PrimeCortexError::Tool(format!("browser.fetch: cannot spawn {binary:?}: {e}"))
    })?;
    // Reap helper for the pre-session attach steps (no session yet to
    // drop): kill + wait + remove profile before returning the error.
    let ws_url = match discover_page(port, budget).await {
        Ok(w) => w,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&profile_dir);
            return Err(e);
        }
    };
    let (ws, _) = match tokio_tungstenite::connect_async(&ws_url).await {
        Ok(v) => v,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&profile_dir);
            return Err(PrimeCortexError::Tool(format!(
                "browser.fetch: CDP connect failed: {e}"
            )));
        }
    };
    let initial_target_id = ws_url.rsplit('/').next().unwrap_or_default().to_owned();
    let (cursor_tx, _) = tokio::sync::broadcast::channel(16);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: target.to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let conn = CdpConn::spawn(
        ws,
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        allow_private,
    );
    let mut sess = BrowserSession {
        owner: "browser.fetch".to_owned(),
        child,
        conn,
        debug_port: port,
        active_target_id: initial_target_id,
        ephemeral_dir: Some(profile_dir),
        width: 1280,
        height: 800,
        dpr: 1.0,
        cursor_x: 640.0,
        cursor_y: 400.0,
        refs: HashMap::new(),
        last_ax_snapshot: None,
        last_screenshot_hash: None,
        diagnostics,
        diagnostics_seen_ts: 0,
        agent_created_tabs: std::collections::HashSet::new(),
        kept_tabs: std::collections::HashSet::new(),
        allow_private_fetch: allow_private,
        cursor_tx,
        frame_tx,
        meta_tx,
    };
    let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Network.enable", serde_json::json!({})).await;
    sess.enable_fetch_guard().await;
    let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
    let nav = sess
        .cdp("Page.navigate", serde_json::json!({ "url": target }))
        .await?;
    if let Some(err_text) = nav.get("errorText").and_then(serde_json::Value::as_str)
        && !err_text.is_empty()
    {
        return Err(PrimeCortexError::Tool(format!(
            "browser.fetch: navigation failed: {err_text}"
        )));
    }
    // Settle-wait for document completion (bounded; mirrors the old
    // load-event wait): evaluate anyway on timeout, like before.
    let settle = Duration::from_secs(10).min(budget);
    let deadline = std::time::Instant::now() + settle;
    while std::time::Instant::now() < deadline {
        if eval_string(&mut sess, "document.readyState").await.as_deref() == Some("complete") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let res = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "(() => ({title: document.title || '', text: (document.body ? document.body.innerText : '')}))()",
                "returnByValue": true,
            }),
        )
        .await?;
    let value = res
        .pointer("/result/value")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let rendered = extract_rendered_text(&value).ok_or_else(|| {
        PrimeCortexError::Tool(
            "browser.fetch: Runtime.evaluate returned no rendered text".to_owned(),
        )
    })?;
    drop(sess); // kills Chromium + removes the ephemeral profile
    Ok(rendered)
}

pub(crate) fn lookup_web_browser(id: &str) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    table
        .get(id)
        .cloned()
        .ok_or_else(|| PrimeCortexError::NotFound(format!("browser session {id:?} not found")))
}

/// Capture a fresh live viewport JPEG frame + current URL/title from a session.
pub async fn web_browser_frame(id: &str) -> Result<BrowserFrame> {
    let arc = lookup_web_browser(id)?;
    let mut s = arc.lock().await;
    let shot = s
        .cdp(
            "Page.captureScreenshot",
            serde_json::json!({ "format": "jpeg", "quality": 75 }),
        )
        .await?;
    let jpeg_base64 = shot
        .get("data")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let url = eval_string(&mut s, "location.href")
        .await
        .unwrap_or_default();
    let title = eval_string(&mut s, "document.title")
        .await
        .unwrap_or_default();
    Ok(BrowserFrame {
        jpeg_base64,
        url,
        title,
        width: s.width,
        height: s.height,
    })
}

/// Navigate a live shared browser session to a URL (adds `https://` if missing).
pub async fn web_browser_navigate(id: &str, raw_url: &str) -> Result<BrowserFrame> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(PrimeCortexError::InvalidInput("url is required".into()));
    }
    let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let arc = lookup_web_browser(id)?;
    {
        let mut s = arc.lock().await;
        s.cdp("Page.navigate", serde_json::json!({ "url": normalized }))
            .await?;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    web_browser_frame(id).await
}

/// Run browser navigation controls (`back`, `forward`, `reload`).
pub async fn web_browser_action(id: &str, action: &str) -> Result<BrowserFrame> {
    let arc = lookup_web_browser(id)?;
    {
        let mut s = arc.lock().await;
        match action {
            "back" => {
                let _ = eval_string(&mut s, "history.back(); ''").await;
            }
            "forward" => {
                let _ = eval_string(&mut s, "history.forward(); ''").await;
            }
            "reload" => {
                let _ = s.cdp("Page.reload", serde_json::json!({})).await;
            }
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "unknown browser action {other:?} (use back|forward|reload)"
                )));
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    web_browser_frame(id).await
}

/// Dispatch a real human mouse event (`mousePressed`, `mouseReleased`, `mouseMoved`, `mouseWheel`, or `click`).
#[allow(clippy::too_many_arguments)]
pub async fn web_browser_mouse(
    id: &str,
    kind: &str,
    x: f64,
    y: f64,
    button: &str,
    click_count: u32,
    delta_x: f64,
    delta_y: f64,
) -> Result<()> {
    let arc = lookup_web_browser(id)?;
    let mut s = arc.lock().await;
    if kind == "click" {
        for ev in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let _ = s
                .cdp(
                    "Input.dispatchMouseEvent",
                    serde_json::json!({
                        "type": ev,
                        "x": x,
                        "y": y,
                        "button": button,
                        "clickCount": click_count.max(1)
                    }),
                )
                .await;
        }
        return Ok(());
    }
    let mut params = serde_json::json!({
        "type": kind,
        "x": x,
        "y": y,
        "button": button,
        "clickCount": click_count.max(1)
    });
    if kind == "mouseWheel" {
        params["deltaX"] = serde_json::json!(delta_x);
        params["deltaY"] = serde_json::json!(delta_y);
    }
    s.cdp("Input.dispatchMouseEvent", params).await?;
    Ok(())
}

/// Dispatch a real human keyboard event (`keyDown`, `keyUp`, `char`, or `text`).
pub async fn web_browser_key(
    id: &str,
    kind: &str,
    key: Option<&str>,
    code: Option<&str>,
    text: Option<&str>,
    modifiers: u32,
) -> Result<()> {
    let arc = lookup_web_browser(id)?;
    let mut s = arc.lock().await;
    if kind == "text" {
        if let Some(t) = text.filter(|t| !t.is_empty()) {
            s.cdp("Input.insertText", serde_json::json!({ "text": t }))
                .await?;
        }
        return Ok(());
    }
    let mut params = serde_json::json!({
        "type": kind,
        "modifiers": modifiers
    });
    if let Some(k) = key {
        params["key"] = serde_json::json!(k);
    }
    if let Some(c) = code {
        params["code"] = serde_json::json!(c);
    }
    if let Some(t) = text {
        params["text"] = serde_json::json!(t);
    }
    s.cdp("Input.dispatchKeyEvent", params).await?;
    Ok(())
}

/// Lock-free, <1ms fire-and-forget mouse event directly over the split CDP actor.
#[allow(clippy::too_many_arguments)]
pub async fn web_browser_mouse_fast(
    id: &str,
    kind: &str,
    x: f64,
    y: f64,
    button: &str,
    buttons: u32,
    click_count: u32,
    delta_x: f64,
    delta_y: f64,
    modifiers: u32,
) -> Result<()> {
    let conn = {
        let arc = lookup_web_browser(id)?;
        let s = arc.lock().await;
        Arc::clone(&s.conn)
    };
    if kind == "click" {
        for ev in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let _ = conn.fire(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": ev,
                    "x": x,
                    "y": y,
                    "button": button,
                    "buttons": if ev == "mousePressed" { buttons.max(1) } else { 0 },
                    "clickCount": click_count.max(1),
                    "modifiers": modifiers
                }),
            );
        }
        return Ok(());
    }
    let mut params = serde_json::json!({
        "type": kind,
        "x": x,
        "y": y,
        "button": button,
        "buttons": buttons,
        "modifiers": modifiers
    });
    if kind == "mousePressed" || kind == "mouseReleased" {
        params["clickCount"] = serde_json::json!(click_count.max(1));
    }
    if kind == "mouseWheel" {
        params["deltaX"] = serde_json::json!(delta_x);
        params["deltaY"] = serde_json::json!(delta_y);
    }
    conn.fire("Input.dispatchMouseEvent", params)
}

/// Lock-free, <1ms fire-and-forget keyboard / paste event directly over the split CDP actor.
#[allow(clippy::too_many_arguments)]
pub async fn web_browser_key_fast(
    id: &str,
    kind: &str,
    key: Option<&str>,
    code: Option<&str>,
    text: Option<&str>,
    key_code: u32,
    modifiers: u32,
) -> Result<()> {
    let conn = {
        let arc = lookup_web_browser(id)?;
        let s = arc.lock().await;
        Arc::clone(&s.conn)
    };
    if kind == "text" || kind == "insert_text" {
        if let Some(t) = text.filter(|t| !t.is_empty()) {
            conn.fire("Input.insertText", serde_json::json!({ "text": t }))?;
        }
        return Ok(());
    }
    let mut params = serde_json::json!({
        "type": kind,
        "modifiers": modifiers,
        "windowsVirtualKeyCode": key_code,
        "nativeVirtualKeyCode": key_code,
    });
    if let Some(k) = key {
        params["key"] = serde_json::json!(k);
    }
    if let Some(c) = code {
        params["code"] = serde_json::json!(c);
    }
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        params["text"] = serde_json::json!(t);
        params["unmodifiedText"] = serde_json::json!(t);
    }
    conn.fire("Input.dispatchKeyEvent", params)
}

/// Query the CSS cursor (`pointer`, `text`, `grab`, `default`, …) at `(x, y)`
/// on the remote Chromium page without blocking input dispatch.
pub async fn web_browser_cursor_at(id: &str, x: f64, y: f64) -> Result<String> {
    let conn = {
        let arc = lookup_web_browser(id)?;
        let s = arc.lock().await;
        Arc::clone(&s.conn)
    };
    let expr = format!(
        "(() => {{\
            const el = document.elementFromPoint({x}, {y});\
            if (!el) return 'default';\
            const c = getComputedStyle(el).cursor;\
            if (c && c !== 'auto') return c;\
            if (el.closest('a,button,[role=button],summary,select,label')) return 'pointer';\
            if (el.matches('input,textarea,[contenteditable]') || el.closest('[contenteditable]')) return 'text';\
            return 'default';\
        }})()"
    );
    let res = conn
        .call(
            "Runtime.evaluate",
            serde_json::json!({ "expression": expr, "returnByValue": true }),
        )
        .await?;
    let cur = res
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    // Sanitize to safe CSS cursor keywords only.
    let safe = match cur {
        "pointer" | "text" | "grab" | "grabbing" | "move" | "not-allowed" | "wait" | "progress"
        | "crosshair" | "help" | "zoom-in" | "zoom-out" | "col-resize" | "row-resize"
        | "ew-resize" | "ns-resize" | "nesw-resize" | "nwse-resize" | "copy" | "cell" | "none" => {
            cur
        }
        _ => "default",
    };
    Ok(safe.to_owned())
}

/// Dynamically resize the Chromium viewport with HiDPI DPR support & restart screencast.
pub async fn web_browser_resize_dpr(id: &str, width: u32, height: u32, dpr: f64) -> Result<()> {
    let w = width.clamp(360, 2560);
    let h = height.clamp(300, 1600);
    let scale = if dpr.is_finite() {
        dpr.clamp(1.0, 2.0)
    } else {
        1.5
    };
    let arc = lookup_web_browser(id)?;
    let mut s = arc.lock().await;
    if s.width == w && s.height == h && (s.dpr - scale).abs() < 0.05 {
        return Ok(());
    }
    s.width = w;
    s.height = h;
    s.dpr = scale;
    let _ = s
        .cdp(
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({
                "width": w,
                "height": h,
                "deviceScaleFactor": scale,
                "mobile": false
            }),
        )
        .await;
    s.meta_tx.send_modify(|m| {
        m.width = w;
        m.height = h;
    });
    s.start_screencast().await;
    Ok(())
}

/// Dynamically resize the Chromium viewport to fill the split-pane edge-to-edge (no black bars).
pub async fn web_browser_resize(id: &str, width: u32, height: u32) -> Result<()> {
    web_browser_resize_dpr(id, width, height, 1.5).await
}

/// Subscribe to the live 60-FPS screencast frames, page metadata, and agent cursor events.
pub async fn web_browser_subscribe_stream(
    id: &str,
) -> Result<(
    watch::Receiver<Option<Arc<BrowserScreencastPacket>>>,
    watch::Receiver<BrowserPageMeta>,
    tokio::sync::broadcast::Receiver<BrowserCursorEvent>,
)> {
    let arc = lookup_web_browser(id)?;
    let s = arc.lock().await;
    s.start_screencast().await;
    Ok((
        s.frame_tx.subscribe(),
        s.meta_tx.subscribe(),
        s.cursor_tx.subscribe(),
    ))
}

/// Subscribe to live agent cursor movements & click events on a browser session.
pub async fn web_browser_subscribe_cursor(
    id: &str,
) -> Result<tokio::sync::broadcast::Receiver<BrowserCursorEvent>> {
    let arc = lookup_web_browser(id)?;
    let s = arc.lock().await;
    Ok(s.cursor_tx.subscribe())
}

async fn attach_session_to_target(
    s: &mut BrowserSession,
    target_id: &str,
    ws_url: &str,
) -> Result<()> {
    let (ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser tab ws connect: {e}")))?;
    let allow_private = s.allow_private_fetch;
    s.conn = CdpConn::spawn(
        ws,
        s.frame_tx.clone(),
        s.meta_tx.clone(),
        Arc::clone(&s.diagnostics),
        allow_private,
    );
    s.active_target_id = target_id.to_owned();
    s.refs.clear();
    let _ = s.cdp("Page.enable", serde_json::json!({})).await;
    let _ = s.cdp("Runtime.enable", serde_json::json!({})).await;
    let _ = s.cdp("Network.enable", serde_json::json!({})).await;
    s.enable_fetch_guard().await;
    let _ = s.cdp("DOM.enable", serde_json::json!({})).await;
    let _ = s.cdp("Accessibility.enable", serde_json::json!({})).await;
    let _ = s
        .cdp(
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({
                "width": s.width,
                "height": s.height,
                "deviceScaleFactor": s.dpr,
                "mobile": false
            }),
        )
        .await;
    apply_authentic_browser_identity(s).await;
    let _ = s
        .cdp(
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({ "source": STEALTH_INIT_SCRIPT }),
        )
        .await;
    let url = eval_string(s, "location.href").await.unwrap_or_default();
    let title = eval_string(s, "document.title").await.unwrap_or_default();
    s.meta_tx.send_modify(|m| {
        m.url = url;
        m.title = title;
        m.width = s.width;
        m.height = s.height;
    });
    s.start_screencast().await;
    Ok(())
}

async fn fetch_page_targets(port: u16) -> Result<Vec<(String, String, String, String)>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("browser targets client: {e}")))?;
    let list: serde_json::Value = client
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser targets list: {e}")))?
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser targets json: {e}")))?;
    let mut out = Vec::new();
    for item in list.as_array().into_iter().flatten() {
        if item.get("type").and_then(|v| v.as_str()) != Some("page") {
            continue;
        }
        let Some(tid) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(ws) = item.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("New Tab")
            .to_owned();
        let url = item
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        out.push((tid.to_owned(), title, url, ws.to_owned()));
    }
    Ok(out)
}

/// List all open Chromium tabs inside a live shared browser session.
pub async fn web_browser_tabs(id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    let (port, active) = {
        let s = arc.lock().await;
        (s.debug_port, s.active_target_id.clone())
    };
    let targets = fetch_page_targets(port).await?;
    Ok(targets
        .into_iter()
        .map(|(tid, title, url, _)| BrowserTabInfo {
            active: tid == active,
            target_id: tid,
            title,
            url,
        })
        .collect())
}

/// Open a new tab inside the same persistent Chromium session and switch to it.
pub async fn web_browser_new_tab(id: &str, url: Option<&str>) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    let port = { arc.lock().await.debug_port };
    let target_url = url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://www.google.com");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab client: {e}")))?;
    let endpoint = format!("http://127.0.0.1:{port}/json/new?{target_url}");
    let created: serde_json::Value = client
        .put(&endpoint)
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab request: {e}")))?
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab json: {e}")))?;
    let tid = created
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PrimeCortexError::Tool("browser new_tab missing target id".into()))?
        .to_owned();
    let ws_url = created
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PrimeCortexError::Tool("browser new_tab missing ws url".into()))?
        .to_owned();
    {
        let mut s = arc.lock().await;
        attach_session_to_target(&mut s, &tid, &ws_url).await?;
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    web_browser_tabs(id).await
}

/// Switch the active tab of a shared Chromium session (both UI stream and agent tools switch).
pub async fn web_browser_switch_tab(id: &str, target_id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    let port = { arc.lock().await.debug_port };
    let targets = fetch_page_targets(port).await?;
    let (_, _, _, ws_url) = targets
        .into_iter()
        .find(|(tid, _, _, _)| tid == target_id)
        .ok_or_else(|| {
            PrimeCortexError::NotFound(format!("browser tab {target_id:?} not found"))
        })?;
    let client = reqwest::Client::new();
    let _ = client
        .get(format!("http://127.0.0.1:{port}/json/activate/{target_id}"))
        .send()
        .await;
    {
        let mut s = arc.lock().await;
        attach_session_to_target(&mut s, target_id, &ws_url).await?;
    }
    web_browser_tabs(id).await
}

/// Close one tab inside a shared Chromium session; closes the browser if it was the last tab.
pub async fn web_browser_close_tab(id: &str, target_id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    let (port, was_active) = {
        let s = arc.lock().await;
        (s.debug_port, s.active_target_id == target_id)
    };
    let targets = fetch_page_targets(port).await?;
    if targets.len() <= 1 {
        let _ = web_browser_close(id);
        return Ok(Vec::new());
    }
    let next = targets
        .iter()
        .find(|(tid, _, _, _)| tid != target_id)
        .cloned();
    if was_active && let Some((ntid, _, _, nws)) = next {
        let mut s = arc.lock().await;
        let _ = attach_session_to_target(&mut s, &ntid, &nws).await;
    }
    let _ = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/json/close/{target_id}"))
        .send()
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    web_browser_tabs(id).await
}

/// Close and terminate a live shared browser session.
pub fn web_browser_close(id: &str) -> Result<bool> {
    let mut table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    Ok(table.remove(id).is_some())
}

/// `browser.open` — launch a persistent stealth Rust-CDP Chromium session.
pub struct BrowserOpenTool;

#[async_trait]
impl Tool for BrowserOpenTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.open".to_owned(),
            description: "Launch a persistent pure-Rust CDP Chromium session (cookies, logins & \
                tabs stay alive across calls; stealth webdriver masking enabled by default). \
                Optionally navigate to an initial URL or attach a persistent profile directory."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Optional browser session id (default: current agent session id)."},
                    "url": {"type": "string", "description": "Optional initial http(s) URL to open."},
                    "profile_dir": {"type": "string", "description": "Optional workspace-relative persistent user-data-dir for cookies/logins."},
                    "stealth": {"type": "boolean", "description": "Inject stealth init script hiding navigator.webdriver (default: true)."}
                },
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let explicit_session = optional_string(&arguments, "session")?.filter(|s| !s.is_empty());
        let explicit_profile = optional_string(&arguments, "profile_dir")?;
        let initial_url = optional_string(&arguments, "url")?;
        if let Some(ref u) = initial_url {
            let parsed = parse_http_url(u)?;
            guard_url(&parsed, false)?;
        }

        // Seamless Human+Agent co-browsing: when no isolated custom session/profile is requested,
        // ALWAYS attach to (or launch) the shared live browser ("shared") so the user watches the
        // agent's human-like mouse glide live in the split-pane and shares persistent logins/cookies.
        if explicit_profile.is_none()
            && (explicit_session.is_none() || explicit_session.as_deref() == Some("shared"))
        {
            let res = web_browser_open("shared", initial_url.as_deref(), None, 1280, 800).await?;
            let mut dismissed: Option<String> = None;
            let mut ax_state = String::new();
            if let Ok(arc) = lookup_web_browser("shared") {
                let mut sess = arc.lock().await;
                if initial_url.is_some() {
                    tokio::time::sleep(Duration::from_millis(1400)).await;
                    dismissed = try_dismiss_consent_banner(&mut sess).await;
                }
                let snap = super::browser_cua::build_ax_snapshot(&mut sess, 150).await;
                ax_state = snap.format_full();
                sess.last_ax_snapshot = Some(snap);
            }
            return Ok(ToolOutput::ok(serde_json::json!({
                "session": "shared",
                "url": res.url,
                "title": res.title,
                "reused_shared": true,
                "dismissed_consent": dismissed,
                "state": ax_state,
                "hint": "Use `browser.cua` with numeric element indices from `state` to click, type, scroll, press keys, and navigate like a human."
            })));
        }

        let key = session_key(ctx, &arguments);
        let stealth = optional_bool(&arguments, "stealth", true)?;
        let chromium = find_chromium_binary()?;
        let port = free_port().await?;

        let (profile_path, ephemeral_dir) = if let Some(rel) = explicit_profile {
            let p = resolve_confined(&ctx.cwd, &rel)?;
            std::fs::create_dir_all(&p)
                .map_err(|e| PrimeCortexError::Tool(format!("browser.open mkdir profile: {e}")))?;
            (p, None)
        } else {
            let dir = std::env::temp_dir()
                .join(format!("primecortex-browser-{}-{port}", std::process::id()));
            std::fs::create_dir_all(&dir).map_err(|e| {
                PrimeCortexError::Tool(format!("browser.open mkdir temp profile: {e}"))
            })?;
            (dir.clone(), Some(dir))
        };

        let profile_path = std::fs::canonicalize(&profile_path).unwrap_or(profile_path);
        let chromium_str = chromium.to_string_lossy().into_owned();
        let mut argv = chromium_argv(&chromium_str, port, &profile_path);
        let tail_url = argv.pop();
        if stealth {
            argv.push("--disable-blink-features=AutomationControlled".to_owned());
            argv.push("--window-size=1280,800".to_owned());
        }
        if let Some(u) = tail_url {
            argv.push(u);
        }

        let mut cmd = Command::new(&chromium);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(chromium_env(&profile_path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().map_err(|e| {
            PrimeCortexError::Tool(format!(
                "browser.open failed to spawn {}: {e}",
                chromium.display()
            ))
        })?;

        let ws_url = discover_page(port, Duration::from_secs(12)).await?;
        let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("browser.open ws connect: {e}")))?;

        let initial_target_id = ws_url.rsplit('/').next().unwrap_or_default().to_owned();
        let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
        let (frame_tx, _) = watch::channel(None);
        let (meta_tx, _) = watch::channel(BrowserPageMeta {
            url: initial_url.clone().unwrap_or_default(),
            title: String::new(),
            width: 1280,
            height: 800,
        });
        let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let conn = CdpConn::spawn(
            ws,
            frame_tx.clone(),
            meta_tx.clone(),
            Arc::clone(&diagnostics),
            false,
        );
        let mut sess = BrowserSession {
            owner: ctx.session_id.clone(),
            child,
            conn,
            debug_port: port,
            active_target_id: initial_target_id,
            ephemeral_dir,
            width: 1280,
            height: 800,
            dpr: 1.5,
            cursor_x: 640.0,
            cursor_y: 400.0,
            refs: HashMap::new(),
            last_ax_snapshot: None,
            last_screenshot_hash: None,
            diagnostics,
            diagnostics_seen_ts: 0,
            agent_created_tabs: std::collections::HashSet::new(),
            kept_tabs: std::collections::HashSet::new(),
        allow_private_fetch: false,
            cursor_tx,
            frame_tx,
            meta_tx,
        };
        let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
        let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
        let _ = sess.cdp("Network.enable", serde_json::json!({})).await;
        sess.enable_fetch_guard().await;
        let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
        let _ = sess
            .cdp("Accessibility.enable", serde_json::json!({}))
            .await;
        if stealth {
            apply_authentic_browser_identity(&mut sess).await;
            let _ = sess
                .cdp(
                    "Page.addScriptToEvaluateOnNewDocument",
                    serde_json::json!({ "source": STEALTH_INIT_SCRIPT }),
                )
                .await;
        }
        if let Some(ref u) = initial_url {
            sess.cdp("Page.navigate", serde_json::json!({ "url": u }))
                .await?;
            tokio::time::sleep(Duration::from_millis(900)).await;
        }

        let title = eval_string(&mut sess, "document.title")
            .await
            .unwrap_or_default();
        let current_url = eval_string(&mut sess, "location.href")
            .await
            .unwrap_or_else(|| initial_url.unwrap_or_default());

        let arc = Arc::new(tokio::sync::Mutex::new(sess));
        if let Ok(mut table) = sessions_table().lock() {
            table.insert(key.clone(), arc);
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "url": current_url,
            "title": title,
            "stealth": stealth,
        })))
    }
}

/// `browser.goto` — navigate an existing persistent browser session to a URL.
pub struct BrowserGotoTool;

#[async_trait]
impl Tool for BrowserGotoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.goto".to_owned(),
            description: "Navigate a persistent browser session (from browser.open) to an http(s) \
                URL while preserving cookies, logins, and storage."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "url": {"type": "string"},
                    "wait_ms": {"type": "integer", "description": "Post-navigation settle time in ms (default 800, max 10000)."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let url = required_string(&arguments, "url")?;
        let parsed = parse_http_url(&url)?;
        guard_url(&parsed, false)?;
        let wait_ms = optional_usize(&arguments, "wait_ms")?
            .unwrap_or(800)
            .min(10_000);

        let arc = get_owned_session(ctx, &key)?;
        let mut sess = arc.lock().await;
        if sess.owner != ctx.session_id && sess.owner != "shared" {
            return Err(PrimeCortexError::Tool(
                "browser session owned by another session".into(),
            ));
        }
        sess.cdp("Page.navigate", serde_json::json!({ "url": url }))
            .await?;
        tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
        let dismissed = try_dismiss_consent_banner(&mut sess).await;
        let title = eval_string(&mut sess, "document.title")
            .await
            .unwrap_or_default();
        let current = eval_string(&mut sess, "location.href").await.unwrap_or(url);
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "url": current,
            "title": title,
            "dismissed_consent": dismissed,
        })))
    }
}

/// `browser.snapshot` — extract compact interactive Accessibility-Tree `@e1/@e2` refs + visible text.
pub struct BrowserSnapshotTool;

#[async_trait]
impl Tool for BrowserSnapshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.snapshot".to_owned(),
            description: "Inspect the current page in a persistent browser session: returns a \
                compact Accessibility-Tree list of interactive elements with `@e1`, `@e2`, ... \
                refs (usable directly in `browser.act`) plus truncated page text."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "max_refs": {"type": "integer", "description": "Max interactive refs (default 80, max 250)."},
                    "max_text_chars": {"type": "integer", "description": "Max visible text chars (default 8000, max 32000)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let max_refs = optional_usize(&arguments, "max_refs")?
            .unwrap_or(80)
            .min(250);
        let max_text = optional_usize(&arguments, "max_text_chars")?
            .unwrap_or(8_000)
            .min(32_000);

        let arc = get_owned_session(ctx, &key)?;
        let mut sess = arc.lock().await;
        let ax = sess
            .cdp("Accessibility.getFullAXTree", serde_json::json!({}))
            .await?;
        let nodes = ax
            .get("nodes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let refs = extract_interactive_ax_refs(&nodes, max_refs);
        sess.refs.clear();
        let mut ref_lines = Vec::with_capacity(refs.len());
        for r in refs {
            ref_lines.push(serde_json::json!({
                "ref": r.ref_id,
                "role": r.role,
                "name": r.name,
            }));
            sess.refs.insert(r.ref_id.clone(), r);
        }
        let title = eval_string(&mut sess, "document.title")
            .await
            .unwrap_or_default();
        let url = eval_string(&mut sess, "location.href")
            .await
            .unwrap_or_default();
        let text = eval_string(&mut sess, "document.body ? document.body.innerText : ''")
            .await
            .unwrap_or_default();
        let text_trimmed: String = text.chars().take(max_text).collect();
        let captcha = detect_captcha_challenge(&url, &title, &text_trimmed);
        if captcha {
            sess.emit_cursor(
                f64::from(sess.width) / 2.0,
                f64::from(sess.height) / 2.0,
                "captcha",
                "Captcha erkannt",
            );
        }

        let mut payload = serde_json::json!({
            "session": key,
            "url": url,
            "title": title,
            "refs": ref_lines,
            "text": text_trimmed,
            "captcha_detected": captcha,
        });
        if captcha {
            payload["captcha_hint"] = serde_json::json!(
                "A CAPTCHA/bot challenge is visible (common on Google Search from datacenter IPs). Ask the user to solve it in the Live Browser or switch to https://duckduckgo.com for web search."
            );
        }
        Ok(ToolOutput::ok(payload))
    }
}

/// `browser.act` — click, type, scroll, or screenshot inside an open persistent browser session.
pub struct BrowserActTool;

#[async_trait]
impl Tool for BrowserActTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.act".to_owned(),
            description: "Interact with the active page of a persistent browser session: \
                `click` or `type` using either an Accessibility ref (`@e1` from browser.snapshot), \
                a CSS selector (searches Shadow DOMs too), or visible button text; `scroll` by \
                delta_y; `dismiss_cookies` to click Cookie/GDPR consent buttons (Zustimmen/Accept) \
                even inside Shadow DOMs or cross-origin iframes; or `screenshot` to a workspace PNG."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "action": {"type": "string", "enum": ["click", "type", "scroll", "dismiss_cookies", "screenshot"]},
                    "target": {"type": "string", "description": "`@e1` ref from browser.snapshot, CSS selector, or visible button text."},
                    "text": {"type": "string", "description": "Text to type (for action=type)."},
                    "submit": {"type": "boolean", "description": "Press Enter after typing."},
                    "delta_y": {"type": "integer", "description": "Scroll delta in pixels (default 600)."},
                    "path": {"type": "string", "description": "Workspace-relative PNG output path for action=screenshot."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let action = required_string(&arguments, "action")?;
        let arc = get_owned_session(ctx, &key)?;
        let mut sess = arc.lock().await;

        match action.as_str() {
            "click" => {
                let target = required_string(&arguments, "target")?;
                click_target(&mut sess, &target).await?;
                tokio::time::sleep(Duration::from_millis(350)).await;
                let url = eval_string(&mut sess, "location.href")
                    .await
                    .unwrap_or_default();
                let title = eval_string(&mut sess, "document.title")
                    .await
                    .unwrap_or_default();
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key, "action": "click", "target": target, "url": url, "title": title
                })))
            }
            "type" => {
                let target = required_string(&arguments, "target")?;
                let text = required_string(&arguments, "text")?;
                let submit = optional_bool(&arguments, "submit", false)?;
                click_target(&mut sess, &target).await?;
                human_type(&mut sess, &text, &target).await?;
                if submit {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    let _ = sess
                        .cdp(
                            "Input.dispatchKeyEvent",
                            serde_json::json!({"type":"keyDown","key":"Enter","code":"Enter","windowsVirtualKeyCode":13}),
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    let _ = sess
                        .cdp(
                            "Input.dispatchKeyEvent",
                            serde_json::json!({"type":"keyUp","key":"Enter","code":"Enter","windowsVirtualKeyCode":13}),
                        )
                        .await;
                }
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key, "action": "type", "target": target, "submitted": submit
                })))
            }
            "scroll" => {
                let dy = arguments
                    .get("delta_y")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(600);
                human_scroll(&mut sess, dy).await;
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key, "action": "scroll", "delta_y": dy
                })))
            }
            "dismiss_cookies" => {
                let clicked = try_dismiss_consent_banner(&mut sess).await;
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key,
                    "action": "dismiss_cookies",
                    "dismissed": clicked.is_some(),
                    "clicked_label": clicked,
                })))
            }
            "screenshot" => {
                let rel = optional_string(&arguments, "path")?
                    .unwrap_or_else(|| "browser-shot.png".to_owned());
                let out_path = resolve_confined(&ctx.cwd, &rel)?;
                let shot = sess
                    .cdp(
                        "Page.captureScreenshot",
                        serde_json::json!({ "format": "png" }),
                    )
                    .await?;
                let b64 = shot
                    .get("data")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| PrimeCortexError::Tool("screenshot returned no data".into()))?;
                let bytes = decode_base64_std(b64)?;
                if let Some(parent) = out_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&out_path, bytes)
                    .map_err(|e| PrimeCortexError::Tool(format!("write screenshot: {e}")))?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key, "action": "screenshot", "path": rel
                })))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "browser.act: unknown action {other:?}"
            ))),
        }
    }
}

/// `browser.eval` — evaluate a JavaScript expression in the open persistent browser session.
pub struct BrowserEvalTool;

#[async_trait]
impl Tool for BrowserEvalTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.eval".to_owned(),
            description: "Evaluate a JavaScript expression for low-level DOM/JS debugging only. \
                DO NOT use `browser.eval` for clicking, typing, navigating, or reading pages — \
                always use `browser.cua` so the user sees genuine human mouse/keyboard control \
                and you receive compact Accessibility-Tree diffs."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "expression": {"type": "string"}
                },
                "required": ["expression"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let expr = required_string(&arguments, "expression")?;
        let arc = get_owned_session(ctx, &key)?;
        let mut sess = arc.lock().await;
        let res = sess
            .cdp(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expr,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        let val = res
            .pointer("/result/value")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "value": val,
        })))
    }
}

/// `browser.tabs` — list all open tabs in the shared Chromium session.
pub struct BrowserTabsTool;

#[async_trait]
impl Tool for BrowserTabsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.tabs".into(),
            description: "List all open Chromium tabs (target_id, title, url, active) in the shared browser session.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let id = resolve_active_session_id(&key)?;
        let tabs = web_browser_tabs(&id).await?;
        Ok(ToolOutput::ok(
            serde_json::json!({ "session": id, "tabs": tabs }),
        ))
    }
}

/// `browser.new_tab` — open an additional tab inside the same shared Chromium session.
pub struct BrowserNewTabTool;

#[async_trait]
impl Tool for BrowserNewTabTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.new_tab".into(),
            description: "Open a new browser tab inside the shared persistent Chromium session (keeps cookies/logins) and make it active.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"session":{"type":"string"},"url":{"type":"string"}},
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let url = optional_string(&arguments, "url")?;
        if let Some(ref u) = url {
            let parsed = parse_http_url(u)?;
            guard_url(&parsed, false)?;
        }
        let id = resolve_active_session_id(&key)?;
        let tabs = web_browser_new_tab(&id, url.as_deref()).await?;
        Ok(ToolOutput::ok(
            serde_json::json!({ "session": id, "tabs": tabs }),
        ))
    }
}

/// `browser.switch_tab` — switch the active tab in the shared Chromium session.
pub struct BrowserSwitchTabTool;

#[async_trait]
impl Tool for BrowserSwitchTabTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.switch_tab".into(),
            description: "Switch the active Chromium tab by `target_id` (from browser.tabs)."
                .into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"session":{"type":"string"},"target_id":{"type":"string"}},
                "required":["target_id"],
                "additionalProperties":false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let tid = required_string(&arguments, "target_id")?;
        let id = resolve_active_session_id(&key)?;
        let tabs = web_browser_switch_tab(&id, &tid).await?;
        Ok(ToolOutput::ok(
            serde_json::json!({ "session": id, "tabs": tabs }),
        ))
    }
}

/// `browser.close_tab` — close one tab inside the shared Chromium session.
pub struct BrowserCloseTabTool;

#[async_trait]
impl Tool for BrowserCloseTabTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.close_tab".into(),
            description: "Close one tab by `target_id` inside the shared Chromium session.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"session":{"type":"string"},"target_id":{"type":"string"}},
                "required":["target_id"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let tid = required_string(&arguments, "target_id")?;
        let id = resolve_active_session_id(&key)?;
        let tabs = web_browser_close_tab(&id, &tid).await?;
        Ok(ToolOutput::ok(
            serde_json::json!({ "session": id, "tabs": tabs }),
        ))
    }
}

fn resolve_active_session_id(key: &str) -> Result<String> {
    let table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    if table.contains_key(key) {
        return Ok(key.to_owned());
    }
    if table.contains_key("shared") {
        return Ok("shared".to_owned());
    }
    if let Some(only) = table.keys().next() {
        return Ok(only.clone());
    }
    Err(PrimeCortexError::NotFound(
        "No live browser session open. Call browser.open or click Start in Live Browser.".into(),
    ))
}

/// `browser.close` — terminate a persistent browser session.
pub struct BrowserCloseTool;

#[async_trait]
impl Tool for BrowserCloseTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.close".to_owned(),
            description: "Close and reap a persistent browser session opened with browser.open."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let removed = sessions_table()
            .lock()
            .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?
            .remove(&key);
        if let Some(arc) = removed {
            let mut sess = arc.lock().await;
            sess.shutdown();
            Ok(ToolOutput::ok(serde_json::json!({
                "session": key,
                "closed": true,
            })))
        } else {
            Ok(ToolOutput::ok(serde_json::json!({
                "session": key,
                "closed": false,
            })))
        }
    }
}

pub(crate) async fn eval_string(sess: &mut BrowserSession, expr: &str) -> Option<String> {
    let res = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": expr, "returnByValue": true }),
        )
        .await
        .ok()?;
    res.pointer("/result/value")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}

/// Detect Google reCAPTCHA / hCaptcha / Cloudflare Turnstile / traffic-light challenges.
pub(crate) fn detect_captcha_challenge(url: &str, title: &str, text: &str) -> bool {
    let url_l = url.to_ascii_lowercase();
    let title_l = title.to_ascii_lowercase();
    let text_l = text.to_ascii_lowercase();
    url_l.contains("/sorry/index")
        || url_l.contains("recaptcha")
        || url_l.contains("hcaptcha")
        || title_l.contains("just a moment")
        || title_l.contains("attention required")
        || text_l.contains("ungewöhnlichen datenverkehr")
        || text_l.contains("unusual traffic")
        || text_l.contains("ich bin kein roboter")
        || text_l.contains("i'm not a robot")
        || text_l.contains("wähle alle bilder mit")
        || text_l.contains("select all images with")
        || text_l.contains("confirm you're not a bot")
        || text_l.contains("verify you are human")
}

/// Deterministic lightweight pseudo-random jitter in `[-1.0, 1.0]` derived from step + timestamp
/// so mouse arcs & typing rhythms vary naturally without external RNG crates.
fn human_jitter(seed: u64) -> f64 {
    let mut x = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    x ^= x >> 33;
    let unit = ((x >> 11) as f64) / ((1_u64 << 53) as f64);
    unit * 2.0 - 1.0
}

/// Move the virtual agent mouse smoothly along a natural cubic Bezier arc with Fitts's-Law
/// ease-in-out timing, dispatching real CDP `mouseMoved` events and live cursor broadcasts
/// so the user watches a fluid human-like hand glide across the screen.
pub(crate) async fn human_move_mouse(sess: &mut BrowserSession, to_x: f64, to_y: f64, label: &str) {
    let from_x = sess.cursor_x.clamp(0.0, f64::from(sess.width));
    let from_y = sess.cursor_y.clamp(0.0, f64::from(sess.height));
    let dx = to_x - from_x;
    let dy = to_y - from_y;
    let dist = dx.hypot(dy);
    if dist < 2.0 {
        sess.cursor_x = to_x;
        sess.cursor_y = to_y;
        sess.emit_cursor(to_x, to_y, "move", label);
        return;
    }

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(17))
        .unwrap_or(17);

    // Perpendicular slight curve offset (realistic wrist arc, never a robotic straight line).
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc = (dist * 0.14).clamp(12.0, 72.0) * if (seed & 1) == 0 { 1.0 } else { -1.0 };
    let c1x = from_x + dx * 0.30 + nx * arc * (0.7 + 0.3 * human_jitter(seed ^ 11));
    let c1y = from_y + dy * 0.30 + ny * arc * (0.7 + 0.3 * human_jitter(seed ^ 23));
    let c2x = from_x + dx * 0.75 + nx * arc * 0.45 * human_jitter(seed ^ 37);
    let c2y = from_y + dy * 0.75 + ny * arc * 0.45 * human_jitter(seed ^ 53);

    // Fitts's Law: ~6 steps for short moves (~65ms), up to 12 steps for long moves (~130ms).
    let steps = ((dist / 55.0).round() as usize).clamp(6, 12);
    for i in 1..=steps {
        let raw_t = (i as f64) / (steps as f64);
        // Smoothstep S-curve: accelerates gently, slows down naturally as it approaches the target.
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let mt = 1.0 - t;
        let x = mt * mt * mt * from_x
            + 3.0 * mt * mt * t * c1x
            + 3.0 * mt * t * t * c2x
            + t * t * t * to_x;
        let y = mt * mt * mt * from_y
            + 3.0 * mt * mt * t * c1y
            + 3.0 * mt * t * t * c2y
            + t * t * t * to_y;
        // Subtle 1px micro-hand tremor mid-flight, zero on final landing pixel.
        let tremor = if i < steps { 1.0 } else { 0.0 };
        let px =
            (x + tremor * human_jitter(seed ^ (i as u64 * 97))).clamp(0.0, f64::from(sess.width));
        let py =
            (y + tremor * human_jitter(seed ^ (i as u64 * 131))).clamp(0.0, f64::from(sess.height));

        sess.cursor_x = px;
        sess.cursor_y = py;
        sess.emit_cursor(px, py, "move", label);
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({"type":"mouseMoved","x":px,"y":py,"button":"none","clickCount":0}),
            )
            .await;
        let delay_ms = 8 + (((human_jitter(seed ^ (i as u64 * 17)) + 1.0) * 3.0) as u64);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
}

/// Human-like click with configurable mouse button, click count, hold duration, and modifier mask.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn human_click_opts(
    sess: &mut BrowserSession,
    x: f64,
    y: f64,
    label: &str,
    button: &str,
    click_count: u32,
    duration_ms: u64,
    modifiers: i64,
) -> Result<()> {
    human_move_mouse(sess, x, y, label).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    sess.emit_cursor(x, y, "click", label);
    for c in 1..=click_count.max(1) {
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": button,
                "clickCount": c,
                "modifiers": modifiers
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(duration_ms.clamp(20, 2000))).await;
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": button,
                "clickCount": c,
                "modifiers": modifiers
            }),
        )
        .await?;
        if c < click_count {
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    }
    Ok(())
}

/// Human-like click: curved mouse glide → brief focus hover → ripple + press → realistic hold → release.
async fn human_click(sess: &mut BrowserSession, x: f64, y: f64, label: &str) -> Result<()> {
    human_click_opts(sess, x, y, label, "left", 1, 40, 0).await
}

/// Human-like drag & drop along a smooth cubic Bezier trajectory with held left mouse button.
pub(crate) async fn human_drag(
    sess: &mut BrowserSession,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
) -> Result<()> {
    human_move_mouse(sess, from_x, from_y, "greift…").await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    sess.emit_cursor(from_x, from_y, "drag", "zieht…");
    sess.cdp(
        "Input.dispatchMouseEvent",
        serde_json::json!({"type":"mousePressed","x":from_x,"y":from_y,"button":"left","clickCount":1}),
    )
    .await?;
    let steps = 10usize;
    for i in 1..=steps {
        let raw_t = (i as f64) / (steps as f64);
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let px = from_x + (to_x - from_x) * t;
        let py = from_y + (to_y - from_y) * t;
        sess.cursor_x = px;
        sess.cursor_y = py;
        sess.emit_cursor(px, py, "move", "zieht…");
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({"type":"mouseMoved","x":px,"y":py,"button":"left","buttons":1,"clickCount":0}),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sess.cdp(
        "Input.dispatchMouseEvent",
        serde_json::json!({"type":"mouseReleased","x":to_x,"y":to_y,"button":"left","clickCount":1}),
    )
    .await?;
    Ok(())
}

/// Human-like character-by-character typing with realistic inter-key cadence.
pub(crate) async fn human_type(sess: &mut BrowserSession, text: &str, label: &str) -> Result<()> {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(29))
        .unwrap_or(29);
    let total = text.chars().count();
    let short_lbl = format!("tippt ({label})");
    sess.emit_cursor(sess.cursor_x, sess.cursor_y, "type", &short_lbl);

    // Snappy human typing cadence (~1s max for long strings).
    // Prefer real keyDown+keyUp events for printable ASCII so controlled inputs,
    // formula editors (MathQuill/Mathegym) and keydown-driven widgets advance the
    // caret properly instead of reversing characters under `Input.insertText`.
    let base_ms: u64 = if total > 40 { 8 } else { 14 };
    for (idx, ch) in text.chars().enumerate() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            let s = ch.to_string();
            let upper = ch.to_ascii_uppercase();
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else if ch == ' ' {
                "Space".to_owned()
            } else {
                String::new()
            };
            let vk = if ch.is_ascii_alphanumeric() || ch == ' ' {
                i64::from(upper as u32)
            } else {
                0
            };
            let modifiers = if ch.is_ascii_uppercase() { 8 } else { 0 };
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyDown",
                        "key": s,
                        "code": code,
                        "text": s,
                        "unmodifiedText": s,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers,
                    }),
                )
                .await;
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyUp",
                        "key": s,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers,
                    }),
                )
                .await;
        } else if ch == '\n' {
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyDown",
                        "key": "Enter",
                        "code": "Enter",
                        "text": "\r",
                        "windowsVirtualKeyCode": 13,
                    }),
                )
                .await;
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyUp",
                        "key": "Enter",
                        "code": "Enter",
                        "windowsVirtualKeyCode": 13,
                    }),
                )
                .await;
        } else {
            let s = ch.to_string();
            sess.cdp("Input.insertText", serde_json::json!({ "text": s }))
                .await?;
        }
        let jitter = ((human_jitter(seed ^ (idx as u64 * 41)) + 1.0) * 16.0) as u64;
        let pause = if ch == ' ' { jitter + 14 } else { jitter };
        tokio::time::sleep(Duration::from_millis(base_ms + pause)).await;
    }
    Ok(())
}

/// Smooth multi-step mouseWheel scrolling at an arbitrary viewport coordinate in any direction.
pub(crate) async fn human_scroll_at(
    sess: &mut BrowserSession,
    cx: f64,
    cy: f64,
    total_dx: f64,
    total_dy: f64,
) {
    human_move_mouse(sess, cx, cy, "scrollt…").await;
    let steps = 10usize;
    let step_dx = total_dx / (steps as f64);
    let step_dy = total_dy / (steps as f64);
    for _ in 0..steps {
        sess.emit_cursor(cx, cy, "scroll", "scrollt…");
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": "mouseWheel",
                    "x": cx,
                    "y": cy,
                    "deltaX": step_dx,
                    "deltaY": step_dy,
                }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(24)).await;
    }
}

/// Smooth multi-step mouseWheel scrolling instead of abrupt `window.scrollBy` jumps.
async fn human_scroll(sess: &mut BrowserSession, total_dy: i64) {
    let cx = f64::from(sess.width) / 2.0;
    let cy = f64::from(sess.height) / 2.0;
    human_scroll_at(sess, cx, cy, 0.0, total_dy as f64).await;
}

/// Normalize a button label for cookie/GDPR consent matching.
fn is_consent_accept_label(raw: &str) -> bool {
    let norm: String = raw
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    matches!(
        norm.as_str(),
        "zustimmen"
            | "alle akzeptieren"
            | "akzeptieren"
            | "alles akzeptieren"
            | "akzeptieren und weiter"
            | "akzeptieren & weiter"
            | "alle cookies akzeptieren"
            | "einverstanden"
            | "alle zulassen"
            | "accept all"
            | "accept"
            | "accept cookies"
            | "accept all cookies"
            | "agree"
            | "i agree"
            | "allow all"
            | "allow all cookies"
            | "ok, verstanden"
            | "verstanden"
    )
}

/// Collect child frame IDs from `Page.getFrameTree` (excluding main frame).
fn collect_child_frames(node: &serde_json::Value, is_root: bool, out: &mut Vec<String>) {
    if !is_root
        && let Some(fid) = node
            .pointer("/frame/id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        out.push(fid.to_owned());
    }
    if let Some(children) = node.get("childFrames").and_then(|v| v.as_array()) {
        for ch in children {
            collect_child_frames(ch, false, out);
        }
    }
}

/// Connect briefly to an Out-Of-Process Cross-Origin `<iframe>` (OOPIF) CDP target and run
/// a `Runtime.evaluate` expression returning a string (used for Sourcepoint/Quantcast/CMP iframes).
pub(crate) async fn eval_in_oopif_target(ws_url: &str, expression: &str) -> Option<String> {
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(3),
        tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .ok()?
    .ok()?;
    let req = serde_json::json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
        }
    });
    ws.send(Message::Text(req.to_string().into())).await.ok()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(500), ws.next()).await
        else {
            break;
        };
        if let Message::Text(txt) = msg
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt)
            && v.get("id").and_then(|x| x.as_u64()) == Some(1)
        {
            return v
                .pointer("/result/result/value")
                .and_then(|x| x.as_str())
                .map(ToOwned::to_owned);
        }
    }
    None
}

/// Find the bounding rect `(left, top, width, height)` of an `<iframe>` in the main page
/// matching the OOPIF target URL so we can convert iframe-local coords to page viewport coords.
pub(crate) async fn find_iframe_viewport_offset(
    sess: &mut BrowserSession,
    iframe_url: &str,
) -> (f64, f64) {
    let url_json = serde_json::to_string(iframe_url).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        r#"(() => {{
          const target = {url_json};
          const frames = Array.from(document.querySelectorAll('iframe'));
          for (const f of frames) {{
            const src = f.src || f.getAttribute('src') || '';
            if (src && (src === target || target.startsWith(src.slice(0, 40)) || src.startsWith(target.slice(0, 40)))) {{
              const r = f.getBoundingClientRect();
              if (r.width > 10 && r.height > 10) return JSON.stringify({{x: r.left, y: r.top}});
            }}
          }}
          for (const f of frames) {{
            const r = f.getBoundingClientRect();
            const cs = getComputedStyle(f);
            if (r.width > 200 && r.height > 150 && (cs.position === 'fixed' || parseInt(cs.zIndex || '0', 10) > 100)) {{
              return JSON.stringify({{x: r.left, y: r.top}});
            }}
          }}
          return '';
        }})()"#
    );
    if let Some(raw) = eval_string(sess, &expr).await
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        return (x, y);
    }
    (0.0, 0.0)
}

/// Automatically detect and human-click Cookie/GDPR consent dialogs ("Zustimmen", "Alle akzeptieren",
/// "Accept all", etc.) across Main DOM, nested Shadow DOMs (Consentmanager/Usercentrics/OneTrust/Cookiebot),
/// Same-Origin `<iframe>`s, AND Out-Of-Process Cross-Origin `<iframe>` Targets (OOPIFs such as
/// Sourcepoint `privacy-mgmt.com`, Google Funding Choices, Quantcast).
pub(crate) async fn try_dismiss_consent_banner(sess: &mut BrowserSession) -> Option<String> {
    const SHADOW_CONSENT_JS: &str = r#"(() => {
      const LABELS = new Set([
        'zustimmen','alle akzeptieren','akzeptieren','alles akzeptieren','akzeptieren und weiter',
        'akzeptieren & weiter','alle cookies akzeptieren','einverstanden','alle zulassen',
        'accept all','accept','accept cookies','accept all cookies','agree','i agree',
        'allow all','allow all cookies','ok, verstanden'
      ]);
      const CMP_RE = /cookie|consent|privacy|datenschutz|gdpr|cmp|onetrust|usercentrics|didomi|sp_message|qc-cmp|quantcast|truste|cookiebot|borlabs|klaro|tcf|dialog|modal|overlay/i;
      const roots = [document];
      const seen = new Set();
      let best = null;
      while (roots.length) {
        const root = roots.shift();
        if (!root || seen.has(root)) continue;
        seen.add(root);
        const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
        for (const el of all) {
          if (el.shadowRoot) roots.push(el.shadowRoot);
          const tag = (el.tagName || '').toUpperCase();
          const role = (el.getAttribute && el.getAttribute('role')) || '';
          if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button' && !(tag === 'INPUT' && (el.type === 'button' || el.type === 'submit'))) continue;
          const txt = ((el.innerText || el.textContent || el.value || el.getAttribute?.('aria-label') || '') + '').trim().toLowerCase().replace(/\s+/g, ' ');
          if (!LABELS.has(txt)) continue;
          const r = el.getBoundingClientRect();
          if (r.width < 32 || r.height < 18 || r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) continue;
          const cs = getComputedStyle(el);
          if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
          let inCtx = false;
          let cur = el;
          for (let d = 0; d < 10 && cur; d++) {
            const idCls = ((cur.id || '') + ' ' + (typeof cur.className === 'string' ? cur.className : '') + ' ' + (cur.getAttribute?.('aria-label') || '')).toString();
            if (CMP_RE.test(idCls)) { inCtx = true; break; }
            if (cur.nodeType === 1) {
              const pcs = getComputedStyle(cur);
              if (pcs.position === 'fixed' || cur.getAttribute?.('role') === 'dialog' || cur.tagName === 'DIALOG') { inCtx = true; break; }
            }
            cur = cur.parentElement || (cur.getRootNode && cur.getRootNode().host) || null;
          }
          if (!inCtx) continue;
          const label = ((el.innerText || el.textContent || el.value || 'Zustimmen') + '').trim().slice(0, 28);
          best = { x: r.left + r.width / 2, y: r.top + r.height / 2, label };
          break;
        }
        if (best) break;
      }
      return best ? JSON.stringify(best) : '';
    })()"#;

    if let Some(raw) = eval_string(sess, SHADOW_CONSENT_JS).await
        && !raw.is_empty()
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        let label = v["label"].as_str().unwrap_or("Zustimmen").to_owned();
        if human_click(sess, x, y, &label).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(450)).await;
            return Some(label);
        }
    }

    let Ok(ft) = sess.cdp("Page.getFrameTree", serde_json::json!({})).await else {
        return None;
    };
    let mut child_frames = Vec::new();
    if let Some(tree) = ft.get("frameTree") {
        collect_child_frames(tree, true, &mut child_frames);
    }
    for fid in child_frames.into_iter().take(12) {
        let Ok(ax) = sess
            .cdp(
                "Accessibility.getFullAXTree",
                serde_json::json!({ "frameId": fid }),
            )
            .await
        else {
            continue;
        };
        let Some(nodes) = ax.get("nodes").and_then(|v| v.as_array()) else {
            continue;
        };
        for node in nodes {
            let role = node
                .pointer("/role/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if role != "button" && role != "link" {
                continue;
            }
            let name = node
                .pointer("/name/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !is_consent_accept_label(name) {
                continue;
            }
            let Some(bid) = node.get("backendDOMNodeId").and_then(|v| v.as_i64()) else {
                continue;
            };
            let Ok(bm) = sess
                .cdp(
                    "DOM.getBoxModel",
                    serde_json::json!({ "backendNodeId": bid }),
                )
                .await
            else {
                continue;
            };
            let Some(c) = bm.pointer("/model/content").and_then(|v| v.as_array()) else {
                continue;
            };
            if c.len() < 8 {
                continue;
            }
            let mut x = (c[0].as_f64().unwrap_or(0.0) + c[4].as_f64().unwrap_or(0.0)) / 2.0;
            let mut y = (c[1].as_f64().unwrap_or(0.0) + c[5].as_f64().unwrap_or(0.0)) / 2.0;
            if let Ok(owner) = sess
                .cdp("DOM.getFrameOwner", serde_json::json!({ "frameId": fid }))
                .await
                && let Some(obid) = owner.get("backendNodeId").and_then(|v| v.as_i64())
                && let Ok(obm) = sess
                    .cdp(
                        "DOM.getBoxModel",
                        serde_json::json!({ "backendNodeId": obid }),
                    )
                    .await
                && let Some(oc) = obm.pointer("/model/content").and_then(|v| v.as_array())
                && oc.len() >= 8
            {
                let ox = oc[0].as_f64().unwrap_or(0.0);
                let oy = oc[1].as_f64().unwrap_or(0.0);
                let ow = oc[4].as_f64().unwrap_or(0.0) - ox;
                let oh = oc[5].as_f64().unwrap_or(0.0) - oy;
                if ox > 1.0 && x < ow && y < oh && x < ox {
                    x += ox;
                    y += oy;
                }
            }
            if x > 5.0 && y > 5.0 && x < f64::from(sess.width) && y < f64::from(sess.height) {
                let label = name.trim().to_owned();
                if human_click(sess, x, y, &label).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    return Some(label);
                }
            }
        }
    }

    // Stage 3: Out-Of-Process Cross-Origin <iframe> CDP targets (OOPIFs — e.g. Sourcepoint
    // `cdn.privacy-mgmt.com`, Quantcast, Google Funding Choices). Under Chrome Site Isolation
    // these iframes have their own CDP target in `/json/list` with `type == "iframe"`.
    if let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        && let Ok(resp) = client
            .get(format!("http://127.0.0.1:{}/json/list", sess.debug_port))
            .send()
            .await
        && let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await
    {
        const OOPIF_CONSENT_JS: &str = r#"(() => {
          const LABELS = new Set([
            'zustimmen','alle akzeptieren','akzeptieren','alles akzeptieren','akzeptieren und weiter',
            'akzeptieren & weiter','alle cookies akzeptieren','einverstanden','alle zulassen',
            'accept all','accept','accept cookies','accept all cookies','agree','i agree',
            'allow all','allow all cookies','ok, verstanden'
          ]);
          const roots = [document];
          const seen = new Set();
          while (roots.length) {
            const root = roots.shift();
            if (!root || seen.has(root)) continue;
            seen.add(root);
            for (const el of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {
              if (el.shadowRoot) roots.push(el.shadowRoot);
              const tag = (el.tagName || '').toUpperCase();
              const role = (el.getAttribute && el.getAttribute('role')) || '';
              if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button') continue;
              const txt = ((el.innerText || el.textContent || el.getAttribute?.('aria-label') || '') + '').trim().toLowerCase().replace(/\s+/g, ' ');
              if (!LABELS.has(txt)) continue;
              const cs = getComputedStyle(el);
              if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
              el.scrollIntoView({ block: 'center', behavior: 'instant' });
              const r = el.getBoundingClientRect();
              if (r.width < 24 || r.height < 16) continue;
              const label = ((el.innerText || el.textContent || 'Zustimmen') + '').trim().slice(0, 28);
              return JSON.stringify({ x: r.left + r.width / 2, y: r.top + r.height / 2, label });
            }
          }
          return '';
        })()"#;

        for t in targets
            .into_iter()
            .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("iframe"))
            .take(6)
        {
            let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
                continue;
            };
            let iframe_url = t.get("url").and_then(|v| v.as_str()).unwrap_or_default();
            if let Some(hit) = eval_in_oopif_target(ws_url, OOPIF_CONSENT_JS).await
                && !hit.is_empty()
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&hit)
                && let (Some(lx), Some(ly)) = (v["x"].as_f64(), v["y"].as_f64())
            {
                let label = v["label"].as_str().unwrap_or("Zustimmen").to_owned();
                let (ox, oy) = find_iframe_viewport_offset(sess, iframe_url).await;
                let abs_x = (ox + lx).clamp(8.0, f64::from(sess.width) - 8.0);
                let abs_y = (oy + ly).clamp(8.0, f64::from(sess.height) - 8.0);
                // Glide the visible human Bezier mouse directly onto the consent button & click!
                let _ = human_click(sess, abs_x, abs_y, &label).await;
                tokio::time::sleep(Duration::from_millis(550)).await;
                return Some(label);
            }
        }
    }
    None
}

async fn click_target(sess: &mut BrowserSession, target: &str) -> Result<()> {
    if target.starts_with("@e") {
        let Some(ax) = sess.refs.get(target).cloned() else {
            return Err(PrimeCortexError::NotFound(format!(
                "unknown ref {target}; call browser.snapshot first"
            )));
        };
        let _ = sess
            .cdp(
                "DOM.scrollIntoViewIfNeeded",
                serde_json::json!({ "backendNodeId": ax.backend_node_id }),
            )
            .await;
        let box_res = sess
            .cdp(
                "DOM.getBoxModel",
                serde_json::json!({ "backendNodeId": ax.backend_node_id }),
            )
            .await?;
        let content = box_res
            .pointer("/model/content")
            .and_then(|v| v.as_array())
            .ok_or_else(|| PrimeCortexError::Tool(format!("ref {target} has no visible box")))?;
        if content.len() < 8 {
            return Err(PrimeCortexError::Tool(format!("ref {target} invalid box")));
        }
        let x = (content[0].as_f64().unwrap_or(0.0) + content[4].as_f64().unwrap_or(0.0)) / 2.0;
        let y = (content[1].as_f64().unwrap_or(0.0) + content[5].as_f64().unwrap_or(0.0)) / 2.0;
        let label = if ax.name.is_empty() {
            ax.role.as_str()
        } else {
            ax.name.as_str()
        };
        human_click(sess, x, y, label).await?;
        return Ok(());
    }
    let selector_json = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        r#"(() => {{
          const q = {selector_json};
          const roots = [document];
          const seen = new Set();
          let el = null;
          while (roots.length && !el) {{
            const root = roots.shift();
            if (!root || seen.has(root)) continue;
            seen.add(root);
            try {{ el = root.querySelector(q); }} catch (_) {{}}
            if (el) break;
            for (const n of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {{
              if (n.shadowRoot) roots.push(n.shadowRoot);
            }}
          }}
          if (!el) {{
            const want = q.replace(/^text:/i, '').trim().toLowerCase();
            const roots2 = [document];
            const seen2 = new Set();
            while (roots2.length && !el) {{
              const root = roots2.shift();
              if (!root || seen2.has(root)) continue;
              seen2.add(root);
              for (const n of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {{
                if (n.shadowRoot) roots2.push(n.shadowRoot);
                const tag = (n.tagName || '').toUpperCase();
                if (tag !== 'BUTTON' && tag !== 'A' && n.getAttribute?.('role') !== 'button') continue;
                const t = ((n.innerText || n.textContent || n.getAttribute?.('aria-label') || '') + '').trim().toLowerCase();
                if (t === want) {{
                  const rr = n.getBoundingClientRect();
                  if (rr.width > 4 && rr.height > 4) {{ el = n; break; }}
                }}
              }}
            }}
          }}
          if (!el) return 'NOT_FOUND';
          el.scrollIntoView({{block:'center',behavior:'instant'}});
          const r = el.getBoundingClientRect();
          return JSON.stringify({{ok:true,x:r.left+r.width/2,y:r.top+r.height/2,label:(el.innerText||el.getAttribute('aria-label')||el.getAttribute('placeholder')||'').trim().slice(0,24)}});
        }})()"#
    );
    let outcome = eval_string(sess, &expr).await.unwrap_or_default();
    if outcome == "NOT_FOUND" || outcome.is_empty() {
        return Err(PrimeCortexError::NotFound(format!(
            "selector {target:?} did not match any element"
        )));
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&outcome)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        let lbl = v["label"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(target);
        human_click(sess, x, y, lbl).await?;
    }
    Ok(())
}

/// Filter Chrome `Accessibility.getFullAXTree` nodes down to clickable/typable interactive refs.
#[must_use]
pub fn extract_interactive_ax_refs(nodes: &[serde_json::Value], max_refs: usize) -> Vec<AxRef> {
    const INTERACTIVE_ROLES: &[&str] = &[
        "button",
        "link",
        "textbox",
        "searchbox",
        "combobox",
        "checkbox",
        "radio",
        "switch",
        "tab",
        "menuitem",
        "option",
    ];
    let mut out = Vec::new();
    for node in nodes {
        if out.len() >= max_refs {
            break;
        }
        if node.get("ignored").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let role = node
            .pointer("/role/value")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !INTERACTIVE_ROLES.contains(&role) {
            continue;
        }
        let Some(backend_node_id) = node.get("backendDOMNodeId").and_then(|v| v.as_i64()) else {
            continue;
        };
        let name = node
            .pointer("/name/value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect::<String>();
        let ref_id = format!("@e{}", out.len() + 1);
        out.push(AxRef {
            ref_id,
            role: role.to_owned(),
            name,
            backend_node_id,
        });
    }
    out
}

pub(crate) fn decode_base64_std_pub(input: &str) -> Result<Vec<u8>> {
    decode_base64_std(input)
}

fn decode_base64_std(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let a = val(chunk[0]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
        let b = val(chunk[1]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 && chunk[3] != b'=' {
                let d =
                    val(chunk[3]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_tree_extractor_assigns_compact_refs_and_skips_ignored_nodes() {
        let nodes = vec![
            serde_json::json!({"role":{"value":"StaticText"},"name":{"value":"Hello"},"backendDOMNodeId":1}),
            serde_json::json!({"ignored":true,"role":{"value":"button"},"name":{"value":"Hidden"},"backendDOMNodeId":2}),
            serde_json::json!({"role":{"value":"textbox"},"name":{"value":"Search"},"backendDOMNodeId":10}),
            serde_json::json!({"role":{"value":"button"},"name":{"value":"Submit"},"backendDOMNodeId":11}),
        ];
        let refs = extract_interactive_ax_refs(&nodes, 50);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].ref_id, "@e1");
        assert_eq!(refs[0].role, "textbox");
        assert_eq!(refs[0].name, "Search");
        assert_eq!(refs[1].ref_id, "@e2");
        assert_eq!(refs[1].backend_node_id, 11);
    }

    #[test]
    fn base64_decoder_roundtrips_known_bytes() {
        assert_eq!(decode_base64_std("SGVsbG8=").expect("b64"), b"Hello");
        assert_eq!(decode_base64_std("YWJj").expect("b64"), b"abc");
    }
}
