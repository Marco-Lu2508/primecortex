//! Real headless-Chromium fetch over the Chrome DevTools Protocol.
//!
//! `browser.fetch` spawns the locally installed Chromium
//! (`PRIMECORTEX_CHROMIUM`, a path to a Chromium/Chrome binary — no
//! download, no bundled browser) with `--headless --remote-debugging-port`,
//! speaks CDP over a loopback WebSocket (`tokio-tungstenite`), navigates,
//! waits for the load event, and extracts rendered text via
//! `Runtime.evaluate` (`document.body.innerText` + `document.title`).
//! Without the env var (or with a missing binary) it returns an honest
//! `Unsupported` — never a static fetch in disguise.
//!
//! Honest limits: one page per call (fresh browser process, killed and
//! reaped after the call); no screenshots, no interaction, no cookie
//! persistence. The SSRF guard of `web.fetch` applies to the start URL
//! (redirects inside the browser are the renderer's, not re-guarded —
//! documented residual risk, same class as `web_http`).

use super::path::truncate_middle;
use super::web_http::{guard_url, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Env var naming the local Chromium/Chrome binary to drive.
pub(crate) const CHROMIUM_ENV: &str = "PRIMECORTEX_CHROMIUM";
/// Default total budget for one browser fetch (spawn + navigate + extract).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the browser fetch budget (seconds).
const MAX_TIMEOUT_SECS: u64 = 120;
/// Textual output cap (characters), same order as `web.fetch`.
const MAX_CONTENT_CHARS: usize = 100_000;

/// Extract rendered text from a CDP `Runtime.evaluate` result value:
/// accepts the `{title, text}` object the tool requests, or a bare
/// string. Pure function so the parsing is unit-testable without a browser.
pub(crate) fn extract_rendered_text(value: &serde_json::Value) -> Option<(Option<String>, String)> {
    if let Some(text) = value.as_str() {
        return Some((None, text.to_owned()));
    }
    let text = value.get("text").and_then(serde_json::Value::as_str)?;
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some((title, text.to_owned()))
}

/// Parse a `/json/list` entry into its `webSocketDebuggerUrl`.
/// Pure function (unit-tested); returns `None` for non-page entries or
/// malformed payloads instead of guessing.
pub(crate) fn page_ws_url(list: &serde_json::Value) -> Option<String> {
    let entries = list.as_array()?;
    for entry in entries {
        let kind = entry.get("type").and_then(serde_json::Value::as_str);
        let url = entry
            .get("webSocketDebuggerUrl")
            .and_then(serde_json::Value::as_str);
        if kind == Some("page") {
            if let Some(url) = url {
                if !url.trim().is_empty() {
                    return Some(url.to_owned());
                }
            }
        }
    }
    None
}

/// `browser.fetch` — JS-rendered fetch via local headless Chromium/CDP.
pub struct BrowserFetchTool;

#[async_trait]
impl Tool for BrowserFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.fetch".to_owned(),
            description: "Fetch a URL through a real headless Chromium (JavaScript rendering \
                 via CDP) and return the rendered text (innerText + title). Requires a local \
                 Chromium binary named by PRIMECORTEX_CHROMIUM; without it this tool honestly \
                 returns Unsupported — use web.fetch for static pages. SSRF guard applies \
                 (allow_private_localhost for local tests only)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to render in a browser."},
                    "timeout_seconds": {"type": "integer", "description": "Total budget in seconds (default 30, max 120)."},
                    "allow_private_localhost": {"type": "boolean", "description": "Allow private/loopback targets (default false; for local tests only)."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let url = super::path::required_string(&arguments, "url")?;
        let timeout_secs = super::path::optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;
        let allow_private =
            super::path::optional_bool(&arguments, "allow_private_localhost", false)?;

        let parsed = parse_http_url(&url)?;
        guard_url(&parsed, allow_private)?;
        let target = parsed.to_string();

        let binary = configured_chromium()?;
        let budget = Duration::from_secs(timeout_secs);
        let rendered = tokio::time::timeout(budget, fetch_rendered(&binary, &target, budget))
            .await
            .map_err(|_| {
                PrimeCortexError::Tool(format!(
                    "browser.fetch: timed out after {timeout_secs}s rendering {url}"
                ))
            })??;

        let (content, truncated) = truncate_middle(&rendered.text, MAX_CONTENT_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "url": target,
            "title": rendered.title,
            "content": content,
            "truncated": truncated,
            "engine": "chromium-cdp",
        })))
    }
}

/// Chromium binary from `PRIMECORTEX_CHROMIUM`, honestly `Unsupported`
/// when unset or pointing at a missing file.
fn configured_chromium() -> Result<String> {
    match std::env::var(CHROMIUM_ENV) {
        Ok(value) if !value.trim().is_empty() => {
            let path = value.trim().to_owned();
            if std::path::Path::new(&path).exists() {
                Ok(path)
            } else {
                Err(PrimeCortexError::Unsupported(format!(
                    "browser.fetch: {CHROMIUM_ENV}={path:?} does not exist; \
                     point it at a local Chromium/Chrome binary or use web.fetch"
                )))
            }
        }
        _ => Err(PrimeCortexError::Unsupported(format!(
            "browser.fetch is not configured: set {CHROMIUM_ENV} to a local \
             Chromium/Chrome binary (headless CDP rendering); use web.fetch for static pages"
        ))),
    }
}

struct Rendered {
    title: Option<String>,
    text: String,
}

/// Spawn Chromium headless on a free loopback debugging port, discover
/// the page target, navigate, wait for load, extract text, and kill +
/// reap the browser process (always, via the guard below).
async fn fetch_rendered(binary: &str, target: &str, budget: Duration) -> Result<Rendered> {
    let port = free_port().await?;
    let mut child = tokio::process::Command::new(binary)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--mute-audio",
            &format!("--remote-debugging-port={port}"),
            "--remote-debugging-address=127.0.0.1",
            "about:blank",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            PrimeCortexError::Tool(format!("browser.fetch: cannot spawn {binary:?}: {e}"))
        })?;

    let result = render_over_cdp(port, target, budget).await;
    let _ = child.kill().await;
    let _ = child.wait().await; // reap: no zombie Chromium
    result
}

/// Pick a currently-free loopback port (bind 0, read it back, drop).
async fn free_port() -> Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: bind failed: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: local_addr failed: {e}")))?
        .port();
    drop(listener);
    Ok(port)
}

/// Poll `http://127.0.0.1:<port>/json/list` until the page target appears.
async fn discover_page(port: u16, budget: Duration) -> Result<String> {
    let deadline = std::time::Instant::now() + budget;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: http client: {e}")))?;
    loop {
        let url = format!("http://127.0.0.1:{port}/json/list");
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(list) = resp.json::<serde_json::Value>().await {
                    if let Some(ws) = page_ws_url(&list) {
                        return Ok(ws);
                    }
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(PrimeCortexError::Tool(
                "browser.fetch: Chromium debugging endpoint never answered".to_owned(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One CDP session: enable Page/Runtime, navigate, await Page.loadEventFired
/// (or fall back to evaluating after a short settle), extract text.
async fn render_over_cdp(port: u16, target: &str, budget: Duration) -> Result<Rendered> {
    let ws_url = discover_page(port, budget).await?;
    let (mut socket, _) = tokio_tungstenite::connect_async(ws_url.as_str())
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP connect failed: {e}")))?;

    let mut next_id: i64 = 0;
    let mut call = |method: &str, params: serde_json::Value| {
        next_id += 1;
        let frame = serde_json::json!({"id": next_id, "method": method, "params": params});
        (next_id, frame.to_string())
    };

    // Await one response by id, skipping events; bounded by budget.
    async fn await_id<S>(socket: &mut S, want: i64, budget: Duration) -> Result<serde_json::Value>
    where
        S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(PrimeCortexError::Tool(
                    "browser.fetch: CDP call timed out".to_owned(),
                ));
            }
            match tokio::time::timeout(remaining, socket.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let value: serde_json::Value = match serde_json::from_str(text.as_ref()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if value.get("id").and_then(serde_json::Value::as_i64) == Some(want) {
                        if let Some(err) = value.get("error") {
                            return Err(PrimeCortexError::Tool(format!(
                                "browser.fetch: CDP error: {err}"
                            )));
                        }
                        return Ok(value
                            .get("result")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null));
                    }
                    // Events (Page.loadEventFired etc.) are skipped here;
                    // the caller waits for load separately.
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => {
                    return Err(PrimeCortexError::Tool(format!(
                        "browser.fetch: CDP socket error: {e}"
                    )));
                }
                Ok(None) => {
                    return Err(PrimeCortexError::Tool(
                        "browser.fetch: CDP socket closed".to_owned(),
                    ));
                }
                Err(_) => {
                    return Err(PrimeCortexError::Tool(
                        "browser.fetch: CDP call timed out".to_owned(),
                    ));
                }
            }
        }
    }

    for (method, params) in [
        ("Page.enable", serde_json::json!({})),
        ("Runtime.enable", serde_json::json!({})),
    ] {
        let (id, frame) = call(method, params);
        socket
            .send(Message::Text(frame.into()))
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP send: {e}")))?;
        let _ = await_id(&mut socket, id, budget).await?;
    }

    // Navigate, then wait (bounded) for the load event or settle delay.
    let (nav_id, frame) = call("Page.navigate", serde_json::json!({"url": target}));
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: score send: {e}")))?;
    let nav = await_id(&mut socket, nav_id, budget).await?;
    if let Some(err_text) = nav.get("errorText").and_then(serde_json::Value::as_str) {
        if !err_text.is_empty() {
            return Err(PrimeCortexError::Tool(format!(
                "browser.fetch: navigation failed: {err_text}"
            )));
        }
    }
    wait_for_load(&mut socket, Duration::from_secs(10)).await;

    let expression = "(() => ({title: document.title || '', \
         text: (document.body ? document.body.innerText : '')}))()";
    let (eval_id, frame) = call(
        "Runtime.evaluate",
        serde_json::json!({
            "expression": expression,
            "returnByValue": true,
        }),
    );
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP send: {e}")))?;
    let result = await_id(&mut socket, eval_id, budget).await?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let (title, text) = extract_rendered_text(&value).ok_or_else(|| {
        PrimeCortexError::Tool(
            "browser.fetch: Runtime.evaluate returned no rendered text".to_owned(),
        )
    })?;
    let _ = socket.send(Message::Close(None)).await;
    Ok(Rendered { title, text })
}

/// Drain events until `Page.loadEventFired` or the budget expires
/// (whichever comes first). Never hangs the fetch: timeout is fine,
/// the subsequent evaluate still runs on whatever rendered.
async fn wait_for_load<S>(socket: &mut S, budget: Duration)
where
    S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let deadline = std::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if text.as_str().contains("Page.loadEventFired") {
                    return;
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return,
        }
    }
}

#[cfg(test)]
#[path = "browser_cdp_tests.rs"]
mod tests;
