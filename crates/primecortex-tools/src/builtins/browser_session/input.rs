//! `web_browser_frame/navigate/action/mouse/key` input surface.
use super::*;

/// Capture a fresh live viewport JPEG frame + current URL/title from a session.
pub async fn web_browser_frame(id: &str) -> Result<BrowserFrame> {
    let arc = lookup_web_browser(id)?;
    let mut s = arc.lock().await;
    let shot = s
        .cdp(
            "Page.captureScreenshot",
            serde_json::json!({ "format": "jpeg", "quality": 92 }),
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
