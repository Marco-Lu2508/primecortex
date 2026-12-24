//! Cursor/resize/subscription surface plus tab attach helpers.
use super::*;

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
    // The desktop app sizes its own view.
    if s.native.is_some() {
        return Ok(());
    }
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
    if let Err(_busy) = arc.try_lock() {
        // A tool is working in it: show that right away.
        let view = stream_views()
            .get(id)
            .map(|v| (v.frames.clone(), v.meta.clone(), v.cursor.resubscribe()));
        if let Some(view) = view {
            return Ok(view);
        }
    }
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

pub(crate) async fn attach_session_to_target(
    s: &mut BrowserSession,
    target_id: &str,
    ws_url: &str,
) -> Result<()> {
    let (ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser tab ws connect: {e}")))?;
    s.conn = CdpConn::spawn_with_policy(
        ws,
        s.frame_tx.clone(),
        s.meta_tx.clone(),
        Arc::clone(&s.diagnostics),
        Arc::clone(&s.allow_private_fetch),
        Arc::clone(&s.private_allowlist),
        (*s.fetch_policy).clone(),
    );
    enable_current_target(s, target_id).await;
    Ok(())
}

/// Pipe-transport twin of [`attach_session_to_target`]: flatten-
/// attach to `target_id` over the existing browser-level pipe
/// connection instead of opening a new per-target WebSocket.
pub(crate) async fn attach_session_to_target_pipe(
    s: &mut BrowserSession,
    target_id: &str,
) -> Result<()> {
    pipe_attach_to_target(&s.conn, target_id).await?;
    enable_current_target(s, target_id).await;
    Ok(())
}

/// Shared post-attach setup (domains, Fetch guard, identity,
/// stealth script, meta, screencast) for both transports.
pub(crate) async fn enable_current_target(s: &mut BrowserSession, target_id: &str) {
    s.active_target_id = target_id.to_owned();
    s.refs.clear();
    if s.native.is_some() {
        enable_native_target(s).await;
        let url = eval_string(s, "location.href").await.unwrap_or_default();
        let title = eval_string(s, "document.title").await.unwrap_or_default();
        s.meta_tx.send_modify(|m| {
            m.url = url;
            m.title = title;
        });
        return;
    }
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
}

pub(crate) async fn fetch_page_targets(port: u16) -> Result<Vec<(String, String, String, String)>> {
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
        if !crate::builtins::browser_cdp::is_loopback_ws_url(ws) {
            continue;
        }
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
