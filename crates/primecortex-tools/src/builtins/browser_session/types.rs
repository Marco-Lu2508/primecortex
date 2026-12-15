//! Session wire types, the stealth init script and diagnostics buffer.
use super::*;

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

pub(crate) const MAX_BROWSER_DIAGNOSTICS: usize = 60;

pub(crate) fn push_diagnostic(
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
