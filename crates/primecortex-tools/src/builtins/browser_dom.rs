//! Interactive headless-Chromium CDP tools: `browser.click`, `browser.type`,
//! and `browser.screenshot`.
//!
//! Each call launches an isolated headless Chromium process (via
//! `PRIMECORTEX_CHROMIUM`, returning an honest `Unsupported` when unset),
//! navigates to the SSRF-guarded URL, performs the requested DOM interaction or
//! screenshot capture over CDP, and returns the updated page snapshot or PNG
//! path. No cookies or logins persist across calls.

use super::browser_cdp::{
    chromium_argv, chromium_env, configured_chromium, discover_page, ephemeral_profile_dir,
    extract_rendered_text, free_port, wait_for_load,
};
use super::path::{
    optional_bool, optional_string, optional_usize, required_string, resolve_confined,
    truncate_middle,
};
use super::web_http::{guard_url, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_SNAPSHOT_CHARS: usize = 32_000;

enum DomAction {
    Click {
        selector: String,
    },
    Type {
        selector: String,
        text: String,
        clear: bool,
        submit: bool,
    },
    Screenshot {
        full_page: bool,
    },
}

struct DomOutcome {
    title: Option<String>,
    url: String,
    text: String,
    screenshot_b64: Option<String>,
}

/// `browser.click` — navigate to `url`, scroll `selector` into view and click it via CDP.
pub struct BrowserClickTool;

/// `browser.type` — navigate to `url`, focus `selector`, type `text` (optionally submit) via CDP.
pub struct BrowserTypeTool;

/// `browser.screenshot` — navigate to `url` and capture a PNG screenshot via CDP.
pub struct BrowserScreenshotTool;

#[async_trait]
impl Tool for BrowserClickTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.click".to_owned(),
            description: "Open a URL in headless Chromium (PRIMECORTEX_CHROMIUM) and click the \
                 first element matching a CSS selector via CDP, returning the resulting title and \
                 page text. Approval-gated because clicks can submit forms or mutate remote state."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to open."},
                    "selector": {"type": "string", "description": "CSS selector of the element to click."},
                    "timeout_seconds": {"type": "integer", "description": "Total budget in seconds (default 30, max 120)."}
                },
                "required": ["url", "selector"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let url = required_string(&arguments, "url")?;
        let selector = required_string(&arguments, "selector")?;
        if selector.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "browser.click `selector` must not be empty".into(),
            ));
        }
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;
        let parsed = parse_http_url(&url)?;
        guard_url(&parsed, false)?;
        let target = parsed.to_string();
        let binary = configured_chromium()?;
        let budget = Duration::from_secs(timeout_secs);
        let outcome =
            run_with_chromium(&binary, &target, DomAction::Click { selector }, budget).await?;
        let (content, truncated) = truncate_middle(&outcome.text, MAX_SNAPSHOT_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "url": outcome.url,
            "title": outcome.title,
            "content": content,
            "truncated": truncated,
            "engine": "chromium-cdp",
        })))
    }
}

#[async_trait]
impl Tool for BrowserTypeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.type".to_owned(),
            description: "Open a URL in headless Chromium (PRIMECORTEX_CHROMIUM), focus a CSS \
                 selector, type text into it (with optional clear and submit), and return the \
                 resulting title and page text. Approval-gated."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to open."},
                    "selector": {"type": "string", "description": "CSS selector of the input/textarea."},
                    "text": {"type": "string", "description": "Text to type into the element."},
                    "clear": {"type": "boolean", "description": "Clear existing value first (default true)."},
                    "submit": {"type": "boolean", "description": "Submit enclosing form / press Enter after typing (default false)."},
                    "timeout_seconds": {"type": "integer", "description": "Total budget in seconds (default 30, max 120)."}
                },
                "required": ["url", "selector", "text"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let url = required_string(&arguments, "url")?;
        let selector = required_string(&arguments, "selector")?;
        let text = required_string(&arguments, "text")?;
        if selector.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "browser.type `selector` must not be empty".into(),
            ));
        }
        let clear = optional_bool(&arguments, "clear", true)?;
        let submit = optional_bool(&arguments, "submit", false)?;
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;
        let parsed = parse_http_url(&url)?;
        guard_url(&parsed, false)?;
        let target = parsed.to_string();
        let binary = configured_chromium()?;
        let budget = Duration::from_secs(timeout_secs);
        let outcome = run_with_chromium(
            &binary,
            &target,
            DomAction::Type {
                selector,
                text,
                clear,
                submit,
            },
            budget,
        )
        .await?;
        let (content, truncated) = truncate_middle(&outcome.text, MAX_SNAPSHOT_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "url": outcome.url,
            "title": outcome.title,
            "content": content,
            "truncated": truncated,
            "engine": "chromium-cdp",
        })))
    }
}

#[async_trait]
impl Tool for BrowserScreenshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.screenshot".to_owned(),
            description: "Render a URL in headless Chromium (PRIMECORTEX_CHROMIUM) and save a \
                 PNG screenshot into the workspace via CDP Page.captureScreenshot."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to capture."},
                    "output_path": {"type": "string", "description": "Workspace-relative PNG output path (default: browser-screenshot.png)."},
                    "full_page": {"type": "boolean", "description": "Capture beyond the viewport (default false)."},
                    "timeout_seconds": {"type": "integer", "description": "Total budget in seconds (default 30, max 120)."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let url = required_string(&arguments, "url")?;
        let out_rel = optional_string(&arguments, "output_path")?
            .unwrap_or_else(|| "browser-screenshot.png".to_owned());
        let full_page = optional_bool(&arguments, "full_page", false)?;
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;
        let parsed = parse_http_url(&url)?;
        guard_url(&parsed, false)?;
        let target = parsed.to_string();
        let binary = configured_chromium()?;
        let out_path = resolve_confined(&ctx.cwd, &out_rel)?;
        let budget = Duration::from_secs(timeout_secs);
        let outcome = run_with_chromium(
            &binary,
            &target,
            DomAction::Screenshot { full_page },
            budget,
        )
        .await?;
        let b64 = outcome.screenshot_b64.ok_or_else(|| {
            PrimeCortexError::Tool("browser.screenshot: CDP returned no image data".into())
        })?;
        let png = decode_base64(&b64)?;
        if let Some(parent) = out_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        }
        tokio::fs::write(&out_path, &png)
            .await
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "url": outcome.url,
            "title": outcome.title,
            "path": out_rel,
            "bytes": png.len(),
            "engine": "chromium-cdp",
        })))
    }
}

async fn run_with_chromium(
    binary: &str,
    target: &str,
    action: DomAction,
    budget: Duration,
) -> Result<DomOutcome> {
    let port = free_port().await?;
    let profile_dir = ephemeral_profile_dir();
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser: create ephemeral profile: {e}")))?;
    let argv = chromium_argv(binary, port, &profile_dir);
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env_clear()
        .kill_on_drop(true);
    for (k, v) in chromium_env(&profile_dir) {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("browser: cannot spawn {binary:?}: {e}")))?;
    let ws_res = discover_page(port, budget).await;
    let res = match ws_res {
        Ok(ws_url) => execute_cdp_action(&ws_url, target, &action, budget).await,
        Err(e) => Err(e),
    };
    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = tokio::fs::remove_dir_all(&profile_dir).await;
    res
}

async fn execute_cdp_action(
    ws_url: &str,
    target: &str,
    action: &DomAction,
    budget: Duration,
) -> Result<DomOutcome> {
    let (mut socket, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser: CDP connect failed: {e}")))?;
    let mut next_id = 0_i64;
    let mut send_call = |method: &str, params: serde_json::Value| {
        next_id += 1;
        let payload = serde_json::json!({"id": next_id, "method": method, "params": params});
        (next_id, payload.to_string())
    };
    for (m, p) in [
        ("Page.enable", serde_json::json!({})),
        ("Runtime.enable", serde_json::json!({})),
    ] {
        let (id, frame) = send_call(m, p);
        socket
            .send(Message::Text(frame.into()))
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("browser: CDP send: {e}")))?;
        let _ = await_cdp_id(&mut socket, id, budget).await?;
    }
    let (nav_id, frame) = send_call("Page.navigate", serde_json::json!({"url": target}));
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser: CDP nav send: {e}")))?;
    let nav = await_cdp_id(&mut socket, nav_id, budget).await?;
    if let Some(err_text) = nav.get("errorText").and_then(serde_json::Value::as_str)
        && !err_text.is_empty()
    {
        return Err(PrimeCortexError::Tool(format!(
            "browser: navigation failed: {err_text}"
        )));
    }
    wait_for_load(&mut socket, Duration::from_secs(10)).await;

    let mut screenshot_b64 = None;
    match action {
        DomAction::Click { selector } => {
            let sel_json = serde_json::to_string(selector)
                .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
            let expr = format!(
                "(() => {{ const el = document.querySelector({sel_json}); if (!el) return {{missing: true}}; el.scrollIntoView({{block:'center'}}); el.click(); return {{ok: true}}; }})()"
            );
            let (id, frame) = send_call(
                "Runtime.evaluate",
                serde_json::json!({"expression": expr, "returnByValue": true}),
            );
            socket
                .send(Message::Text(frame.into()))
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("browser.click send: {e}")))?;
            let res = await_cdp_id(&mut socket, id, budget).await?;
            if res
                .pointer("/result/value/missing")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Err(PrimeCortexError::NotFound(format!(
                    "browser.click: selector not found: {selector}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        DomAction::Type {
            selector,
            text,
            clear,
            submit,
        } => {
            let sel_json = serde_json::to_string(selector)
                .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
            let txt_json =
                serde_json::to_string(text).map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
            let expr = format!(
                "(() => {{ const el = document.querySelector({sel_json}); if (!el) return {{missing: true}}; el.focus(); if ({clear}) el.value = ''; el.value = el.value + {txt_json}; el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); if ({submit}) {{ if (el.form && el.form.requestSubmit) el.form.requestSubmit(); else el.dispatchEvent(new KeyboardEvent('keydown', {{key:'Enter', bubbles:true}})); }} return {{ok: true}}; }})()"
            );
            let (id, frame) = send_call(
                "Runtime.evaluate",
                serde_json::json!({"expression": expr, "returnByValue": true}),
            );
            socket
                .send(Message::Text(frame.into()))
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("browser.type send: {e}")))?;
            let res = await_cdp_id(&mut socket, id, budget).await?;
            if res
                .pointer("/result/value/missing")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Err(PrimeCortexError::NotFound(format!(
                    "browser.type: selector not found: {selector}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        DomAction::Screenshot { full_page } => {
            let (id, frame) = send_call(
                "Page.captureScreenshot",
                serde_json::json!({"format": "png", "fromSurface": true, "captureBeyondViewport": full_page}),
            );
            socket
                .send(Message::Text(frame.into()))
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("browser.screenshot send: {e}")))?;
            let shot = await_cdp_id(&mut socket, id, budget).await?;
            screenshot_b64 = shot
                .get("data")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
        }
    }

    let (eval_id, frame) = send_call(
        "Runtime.evaluate",
        serde_json::json!({
            "expression": "(() => ({title: document.title || '', url: location.href || '', text: (document.body ? document.body.innerText : '')}))()",
            "returnByValue": true
        }),
    );
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser: eval send: {e}")))?;
    let eval_res = await_cdp_id(&mut socket, eval_id, budget).await?;
    let value = eval_res
        .pointer("/result/value")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let final_url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(target)
        .to_owned();
    let (title, text) = extract_rendered_text(&value).unwrap_or((None, String::new()));
    let _ = socket.send(Message::Close(None)).await;
    Ok(DomOutcome {
        title,
        url: final_url,
        text,
        screenshot_b64,
    })
}

async fn await_cdp_id<S>(socket: &mut S, want: i64, budget: Duration) -> Result<serde_json::Value>
where
    S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let deadline = std::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(PrimeCortexError::Tool("browser: CDP timed out".into()));
        }
        match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_ref()) else {
                    continue;
                };
                if value.get("id").and_then(serde_json::Value::as_i64) == Some(want) {
                    if let Some(err) = value.get("error") {
                        return Err(PrimeCortexError::Tool(format!("browser: CDP error: {err}")));
                    }
                    return Ok(value
                        .get("result")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null));
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => return Err(PrimeCortexError::Tool(format!("browser: CDP: {e}"))),
            Ok(None) => return Err(PrimeCortexError::Tool("browser: CDP closed".into())),
            Err(_) => return Err(PrimeCortexError::Tool("browser: CDP timed out".into())),
        }
    }
}

pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err(PrimeCortexError::Tool("invalid base64 length".into()));
    }
    let val = |b: u8| -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(PrimeCortexError::Tool(format!("invalid base64 byte {b}"))),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn base64_decode_roundtrip_handles_padding() {
        assert_eq!(decode_base64("SGVsbG8=").expect("b64"), b"Hello");
        assert_eq!(decode_base64("AQID").expect("b64"), &[1, 2, 3]);
    }

    #[tokio::test]
    async fn execute_cdp_action_drives_click_type_and_screenshot_against_fake_ws() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream)
                        .await
                        .expect("ws accept");
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&txt).expect("json");
                        let id = req["id"].as_i64().unwrap_or(1);
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "Page.navigate" => {
                                let _ = ws
                                    .send(Message::Text(
                                        serde_json::json!({"method":"Page.loadEventFired"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                serde_json::json!({})
                            }
                            "Page.captureScreenshot" => serde_json::json!({"data": "iVBORw=="}),
                            "Runtime.evaluate" => serde_json::json!({
                                "result": {
                                    "value": {
                                        "ok": true,
                                        "title": "After Action",
                                        "url": "http://127.0.0.1/done",
                                        "text": "clicked ok"
                                    }
                                }
                            }),
                            _ => serde_json::json!({}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                serde_json::json!({"id": id, "result": result})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                });
            }
        });

        let ws_url = format!("ws://{addr}/devtools/page/1");
        let budget = Duration::from_secs(5);
        let clicked = execute_cdp_action(
            &ws_url,
            "http://127.0.0.1/",
            &DomAction::Click {
                selector: "button#go".into(),
            },
            budget,
        )
        .await
        .expect("click");
        assert_eq!(clicked.title.as_deref(), Some("After Action"));
        assert_eq!(clicked.text, "clicked ok");

        let typed = execute_cdp_action(
            &ws_url,
            "http://127.0.0.1/",
            &DomAction::Type {
                selector: "input[name=q]".into(),
                text: "rust".into(),
                clear: true,
                submit: true,
            },
            budget,
        )
        .await
        .expect("type");
        assert_eq!(typed.url, "http://127.0.0.1/done");

        let shot = execute_cdp_action(
            &ws_url,
            "http://127.0.0.1/",
            &DomAction::Screenshot { full_page: false },
            budget,
        )
        .await
        .expect("shot");
        assert_eq!(
            decode_base64(shot.screenshot_b64.as_deref().unwrap()).unwrap(),
            vec![137, 80, 78, 71]
        );
    }
}
