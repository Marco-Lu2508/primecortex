//! `browser.eval`, `browser.screenshot`, `browser.close` plus eval/captcha helpers.
use super::*;
use async_trait::async_trait;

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
                    "session": {"type": "string", "description": "Optional browser session id (default: the turn's last-used browser session, else the shared session from browser.open)."},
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
        let arguments =
            normalize_browser_args("browser.eval", &arguments, &["session", "expression"])?;
        let key = resolve_browser_session(ctx, &arguments)?;
        let expr = required_string(&arguments, "expression")?;
        let arc = get_owned_session(ctx, &key).await?;
        let mut sess = arc.lock().await;
        // Developer mode (row B9): raw CDP needs the master switch
        // plus a per-site approval. Sign-in pause (B12) blocks reads.
        {
            let cur = eval_string(&mut sess, "location.href")
                .await
                .unwrap_or_default();
            guard_cdp(ctx, &sess, &cur).await?;
            guard_sign_in(&sess, &cur)?;
        }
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

/// `browser.screenshot` — PNG of the current page in an open persistent
/// session (replaces the stateless dom tool: no new browser launch).
pub struct BrowserScreenshotTool;

#[async_trait]
impl Tool for BrowserScreenshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.screenshot".to_owned(),
            description: "Capture a PNG screenshot of the current page in an open browser \
                session (from browser.open) via CDP and save it to a workspace path. \
                Read-only with respect to the page itself."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Optional browser session id (default: the turn's last-used browser session, else the shared session from browser.open)."},
                    "output_path": {"type": "string", "description": "Workspace-relative PNG output path (default: browser-screenshot.png)."},
                    "full_page": {"type": "boolean", "description": "Capture beyond the viewport (default false)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            // TOOLS-12: writes/truncates the output_path file
            // (checkpoint/ledger coverage, no parallel-write race).
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let arguments = normalize_browser_args(
            "browser.screenshot",
            &arguments,
            &["session", "output_path", "full_page"],
        )?;
        let key = resolve_browser_session(ctx, &arguments)?;
        let out_rel = optional_string(&arguments, "output_path")?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "browser-screenshot.png".to_owned());
        let full_page = optional_bool(&arguments, "full_page", false)?;
        let arc = get_owned_session(ctx, &key).await?;
        let mut sess = arc.lock().await;
        {
            let cur = eval_string(&mut sess, "location.href")
                .await
                .unwrap_or_default();
            guard_sign_in(&sess, &cur)?;
        }
        let shot = sess
            .cdp(
                "Page.captureScreenshot",
                serde_json::json!({
                    "format": "png",
                    "fromSurface": true,
                    "captureBeyondViewport": full_page
                }),
            )
            .await?;
        let b64 = shot.get("data").and_then(|v| v.as_str()).ok_or_else(|| {
            PrimeCortexError::Tool("browser.screenshot: CDP returned no image data".into())
        })?;
        let bytes = decode_base64_std(b64)?;
        let url = eval_string(&mut sess, "location.href")
            .await
            .unwrap_or_default();
        let out_path = resolve_confined_no_git(&ctx.cwd, &out_rel)?;
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PrimeCortexError::Tool(format!("browser.screenshot mkdir: {e}")))?;
        }
        std::fs::write(&out_path, &bytes)
            .map_err(|e| PrimeCortexError::Tool(format!("browser.screenshot write: {e}")))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "url": url,
            "path": out_rel,
            "bytes": bytes.len(),
        })))
    }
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
            // TOOLS-12: closing kills a live browser session.
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let arguments = normalize_browser_args("browser.close", &arguments, &["session"])?;
        let key = resolve_browser_session_or_shared(ctx, &arguments);
        if is_user_browser(&key).await {
            return Ok(ToolOutput::ok(serde_json::json!({
                "session": key,
                "closed": false,
                "note": "this is the user's own browser; it stays open",
            })));
        }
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
