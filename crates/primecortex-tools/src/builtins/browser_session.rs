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

use super::browser_cdp::{chromium_argv, chromium_env, discover_page, free_port};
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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

type CdpWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Stealth initialization script injected before page scripts via CDP.
pub const STEALTH_INIT_SCRIPT: &str = r#"
(() => {
  try {
    Object.defineProperty(navigator, 'webdriver', { get: () => undefined });
    Object.defineProperty(navigator, 'languages', { get: () => ['en-US', 'en'] });
    Object.defineProperty(navigator, 'plugins', { get: () => [1, 2, 3, 4, 5] });
    if (!window.chrome) { window.chrome = { runtime: {} }; }
  } catch (_) {}
})();
"#;

/// Interactive Accessibility-Tree element reference returned by `browser.snapshot`.
#[derive(Debug, Clone)]
pub struct AxRef {
    pub ref_id: String,
    pub role: String,
    pub name: String,
    pub backend_node_id: i64,
}

struct BrowserSession {
    owner: String,
    child: Child,
    ws: CdpWs,
    next_id: u64,
    ephemeral_dir: Option<PathBuf>,
    refs: HashMap<String, AxRef>,
}

impl BrowserSession {
    async fn cdp(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.next_id += 1;
        let id = self.next_id;
        let req = serde_json::json!({ "id": id, "method": method, "params": params });
        self.ws
            .send(Message::Text(req.to_string().into()))
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("browser cdp send {method}: {e}")))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(PrimeCortexError::Tool(format!(
                    "browser cdp timeout waiting for {method}"
                )));
            }
            let frame = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| {
                    PrimeCortexError::Tool(format!("browser cdp timeout waiting for {method}"))
                })?;
            let Some(msg) = frame else {
                return Err(PrimeCortexError::Tool("browser cdp socket closed".into()));
            };
            let msg = msg.map_err(|e| PrimeCortexError::Tool(format!("browser cdp read: {e}")))?;
            let Message::Text(txt) = msg else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
                continue;
            };
            if val.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = val.get("error") {
                return Err(PrimeCortexError::Tool(format!(
                    "browser cdp {method} error: {err}"
                )));
            }
            return Ok(val.get("result").cloned().unwrap_or(serde_json::json!({})));
        }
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
    let Some(s) = table.get(key) else {
        return Err(PrimeCortexError::NotFound(format!(
            "browser session {key:?} not found (call browser.open first)"
        )));
    };
    let s_clone = Arc::clone(s);
    drop(table);
    let _ = ctx;
    Ok(s_clone)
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
        let key = session_key(ctx, &arguments);
        let initial_url = optional_string(&arguments, "url")?;
        if let Some(ref u) = initial_url {
            let parsed = parse_http_url(u)?;
            guard_url(&parsed, false)?;
        }
        let stealth = optional_bool(&arguments, "stealth", true)?;
        let chromium = find_chromium_binary()?;
        let port = free_port().await?;

        let (profile_path, ephemeral_dir) = if let Some(rel) =
            optional_string(&arguments, "profile_dir")?
        {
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

        let chromium_str = chromium.to_string_lossy().into_owned();
        let mut argv = chromium_argv(&chromium_str, port, &profile_path);
        if stealth {
            argv.push("--disable-blink-features=AutomationControlled".to_owned());
            argv.push("--window-size=1280,800".to_owned());
        }

        let mut cmd = Command::new(&chromium);
        cmd.args(&argv)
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

        let mut sess = BrowserSession {
            owner: ctx.session_id.clone(),
            child,
            ws,
            next_id: 0,
            ephemeral_dir,
            refs: HashMap::new(),
        };
        let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
        let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
        let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
        let _ = sess
            .cdp("Accessibility.enable", serde_json::json!({}))
            .await;
        if stealth {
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
        if sess.owner != ctx.session_id {
            return Err(PrimeCortexError::Tool(
                "browser session owned by another session".into(),
            ));
        }
        sess.cdp("Page.navigate", serde_json::json!({ "url": url }))
            .await?;
        tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
        let title = eval_string(&mut sess, "document.title")
            .await
            .unwrap_or_default();
        let current = eval_string(&mut sess, "location.href").await.unwrap_or(url);
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "url": current,
            "title": title,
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

        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "url": url,
            "title": title,
            "refs": ref_lines,
            "text": text_trimmed,
        })))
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
                `click` or `type` using either an Accessibility ref (`@e1` from browser.snapshot) \
                or a CSS selector, `scroll` by delta_y, or `screenshot` to a workspace PNG."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "action": {"type": "string", "enum": ["click", "type", "scroll", "screenshot"]},
                    "target": {"type": "string", "description": "`@e1` ref from browser.snapshot or CSS selector."},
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
                sess.cdp("Input.insertText", serde_json::json!({ "text": text }))
                    .await?;
                if submit {
                    let _ = sess
                        .cdp(
                            "Input.dispatchKeyEvent",
                            serde_json::json!({"type":"keyDown","key":"Enter","code":"Enter","windowsVirtualKeyCode":13}),
                        )
                        .await;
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
                let _ = eval_string(
                    &mut sess,
                    &format!("window.scrollBy(0, {dy}); String(window.scrollY)"),
                )
                .await;
                Ok(ToolOutput::ok(serde_json::json!({
                    "session": key, "action": "scroll", "delta_y": dy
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
            description: "Evaluate a JavaScript expression inside an open persistent browser \
                session and return its JSON value."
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

/// `browser.close` — cleanly terminate a persistent browser session.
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

async fn eval_string(sess: &mut BrowserSession, expr: &str) -> Option<String> {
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

async fn click_target(sess: &mut BrowserSession, target: &str) -> Result<()> {
    if target.starts_with("@e") {
        let Some(ax) = sess.refs.get(target).cloned() else {
            return Err(PrimeCortexError::NotFound(format!(
                "unknown ref {target}; call browser.snapshot first"
            )));
        };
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
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}),
        )
        .await?;
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({"type":"mouseReleased","x":x,"y":y,"button":"left","clickCount":1}),
        )
        .await?;
        return Ok(());
    }
    let selector_json = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        "(() => {{ const el = document.querySelector({selector_json}); if (!el) return 'NOT_FOUND'; el.scrollIntoView({{block:'center'}}); el.focus?.(); el.click(); return 'OK'; }})()"
    );
    let outcome = eval_string(sess, &expr).await.unwrap_or_default();
    if outcome != "OK" {
        return Err(PrimeCortexError::NotFound(format!(
            "selector {target:?} did not match any element"
        )));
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
