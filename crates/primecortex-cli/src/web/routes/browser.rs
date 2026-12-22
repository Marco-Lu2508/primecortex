//! Browser session handlers (Chromium sessions, tabs, and WS
//! control channel).

use super::*;

#[derive(Deserialize)]
pub(crate) struct ListBrowserQuery {
    /// Chat whose agent the panel follows.
    #[serde(default)]
    pub(crate) chat: Option<String>,
}

pub(crate) async fn list_browser_sessions_handler(
    axum::extract::Query(query): axum::extract::Query<ListBrowserQuery>,
) -> Json<serde_json::Value> {
    let chromium = primecortex_tools::web_browser_available();
    let sessions = primecortex_tools::web_browser_list().await;
    Json(serde_json::json!({
        "available": chromium.is_some(),
        "chromium_path": chromium,
        "sessions": sessions,
        "current": query.chat.as_deref().and_then(primecortex_tools::current_browser_session),
    }))
}

#[derive(Deserialize)]
pub(crate) struct OpenBrowserBody {
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default = "default_bw")]
    pub(crate) width: u32,
    #[serde(default = "default_bh")]
    pub(crate) height: u32,
}

pub(crate) const fn default_bw() -> u32 {
    1280
}

pub(crate) const fn default_bh() -> u32 {
    800
}

/// A browser session id is a single safe path segment (WEB-8):
/// 1–64 chars of `[A-Za-z0-9_-]`. Anything else (dots, slashes,
/// spaces) could aim the Chromium profile dir outside
/// `<data_dir>/browser-profile/`.
pub(crate) fn valid_browser_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) async fn open_browser_session_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = body
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "shared".to_owned());
    if !valid_browser_session_id(&id) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid browser session id (use 1-64 letters, digits, '_' or '-')",
        ));
    }
    let profile_base = web_data_dir(&state).join("browser-profile");
    let profile_dir = profile_base.join(&id);
    // Defence in depth: the validated single segment already
    // guarantees this, but never hand Chromium a profile path
    // outside the profile base.
    if profile_dir.parent() != Some(profile_base.as_path()) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid browser session id (profile path escapes the browser-profile dir)",
        ));
    }
    let info = primecortex_tools::web_browser_open(
        &id,
        body.url.as_deref(),
        Some(&profile_dir),
        body.width,
        body.height,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "session": info })))
}

#[derive(Deserialize)]
pub(crate) struct NavigateBrowserBody {
    pub(crate) id: String,
    pub(crate) url: String,
}

pub(crate) async fn navigate_browser_handler(
    Json(body): Json<NavigateBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_navigate(&body.id, &body.url)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

#[derive(Deserialize)]
pub(crate) struct ActionBrowserBody {
    pub(crate) id: String,
    pub(crate) action: String,
}

pub(crate) async fn action_browser_handler(
    Json(body): Json<ActionBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_action(&body.id, &body.action)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

pub(crate) async fn frame_browser_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_frame(&id)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

#[derive(Deserialize)]
pub(crate) struct MouseBrowserBody {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) x: f64,
    pub(crate) y: f64,
    #[serde(default = "default_mouse_btn")]
    pub(crate) button: String,
    #[serde(default = "default_click_cnt")]
    pub(crate) click_count: u32,
    #[serde(default)]
    pub(crate) delta_x: f64,
    #[serde(default)]
    pub(crate) delta_y: f64,
}

pub(crate) fn default_mouse_btn() -> String {
    "left".to_owned()
}

pub(crate) const fn default_click_cnt() -> u32 {
    1
}

pub(crate) async fn mouse_browser_handler(
    Json(body): Json<MouseBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_mouse(
        &body.id,
        &body.kind,
        body.x,
        body.y,
        &body.button,
        body.click_count,
        body.delta_x,
        body.delta_y,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct KeyBrowserBody {
    pub(crate) id: String,
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) key: Option<String>,
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) text: Option<String>,
    #[serde(default)]
    pub(crate) modifiers: u32,
}

pub(crate) async fn key_browser_handler(
    Json(body): Json<KeyBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_key(
        &body.id,
        &body.kind,
        body.key.as_deref(),
        body.code.as_deref(),
        body.text.as_deref(),
        body.modifiers,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub(crate) async fn ws_browser_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    validate_ws_origin(&state, &headers).await?;
    // Subscribe to the 60-FPS compositor screencast + live metadata + agent cursor stream.
    let (mut frame_rx, mut meta_rx, mut cursor_rx) =
        primecortex_tools::web_browser_subscribe_stream(&id)
            .await
            .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        let (ui_cursor_tx, mut ui_cursor_rx) = tokio::sync::mpsc::channel::<String>(8);
        let send_task = tokio::spawn(async move {
            // Immediately push current metadata & latest cached frame (if any) on connect.
            let initial_meta = meta_rx.borrow().clone();
            let meta_json = serde_json::json!({ "type": "meta", "meta": initial_meta }).to_string();
            if sender.send(Message::Text(meta_json.into())).await.is_err() {
                return;
            }
            let initial_pkt = frame_rx.borrow().clone();
            if let Some(pkt) = initial_pkt
                && sender
                    .send(Message::Binary(pkt.jpeg.clone().into()))
                    .await
                    .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    changed = frame_rx.changed() => {
                        if changed.is_err() { break; }
                        let maybe_pkt = frame_rx.borrow_and_update().clone();
                        if let Some(pkt) = maybe_pkt
                            && sender.send(Message::Binary(pkt.jpeg.clone().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(css_cursor) = ui_cursor_rx.recv() => {
                        let payload = serde_json::json!({ "type": "ui_cursor", "cursor": css_cursor }).to_string();
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    changed = meta_rx.changed() => {
                        if changed.is_err() { break; }
                        let meta = meta_rx.borrow_and_update().clone();
                        let payload = serde_json::json!({ "type": "meta", "meta": meta }).to_string();
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    ev = cursor_rx.recv() => {
                        match ev {
                            Ok(c) => {
                                let payload = serde_json::json!({ "type": "cursor", "cursor": c }).to_string();
                                if sender.send(Message::Text(payload.into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        let mut last_cursor_probe = tokio::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(tokio::time::Instant::now);
        let last_css_cursor = Arc::new(tokio::sync::Mutex::new(String::from("default")));
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(txt) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match val.get("type").and_then(|v| v.as_str()) {
                            Some("resize") => {
                                let w = u32::try_from(val["width"].as_u64().unwrap_or(1280))
                                    .unwrap_or(1280);
                                let h = u32::try_from(val["height"].as_u64().unwrap_or(800))
                                    .unwrap_or(800);
                                let dpr = val["dpr"].as_f64().unwrap_or(1.5);
                                let _ = primecortex_tools::web_browser_resize_dpr(&id, w, h, dpr)
                                    .await;
                            }
                            Some("mouse") => {
                                let kind = val["kind"].as_str().unwrap_or("mouseMoved");
                                let x = val["x"].as_f64().unwrap_or(0.0);
                                let y = val["y"].as_f64().unwrap_or(0.0);
                                let btn = val["button"].as_str().unwrap_or("none");
                                let buttons =
                                    u32::try_from(val["buttons"].as_u64().unwrap_or(0))
                                        .unwrap_or(0);
                                let cnt = u32::try_from(val["click_count"].as_u64().unwrap_or(1))
                                    .unwrap_or(1);
                                let dx = val["delta_x"].as_f64().unwrap_or(0.0);
                                let dy = val["delta_y"].as_f64().unwrap_or(0.0);
                                let mods = u32::try_from(val["modifiers"].as_u64().unwrap_or(0))
                                    .unwrap_or(0);
                                let _ = primecortex_tools::web_browser_mouse_fast(
                                    &id, kind, x, y, btn, buttons, cnt, dx, dy, mods,
                                )
                                .await;
                                // Non-blocking hover cursor detection (~16 Hz max) so links/inputs show native pointer/I-beam.
                                if kind == "mouseMoved"
                                    && buttons == 0
                                    && last_cursor_probe.elapsed()
                                        >= std::time::Duration::from_millis(60)
                                {
                                    last_cursor_probe = tokio::time::Instant::now();
                                    let id_probe = id.clone();
                                    let tx_probe = ui_cursor_tx.clone();
                                    let prev_cur = Arc::clone(&last_css_cursor);
                                    tokio::spawn(async move {
                                        if let Ok(cur) =
                                            primecortex_tools::web_browser_cursor_at(&id_probe, x, y)
                                                .await
                                        {
                                            let mut guard = prev_cur.lock().await;
                                            if *guard != cur {
                                                *guard = cur.clone();
                                                let _ = tx_probe.try_send(cur);
                                            }
                                        }
                                    });
                                }
                            }
                            Some("key") => {
                                let kind = val["kind"].as_str().unwrap_or("keyDown");
                                let key = val["key"].as_str();
                                let code = val["code"].as_str();
                                let text = val["text"].as_str();
                                let key_code =
                                    u32::try_from(val["key_code"].as_u64().unwrap_or(0))
                                        .unwrap_or(0);
                                let mods = u32::try_from(val["modifiers"].as_u64().unwrap_or(0))
                                    .unwrap_or(0);
                                let _ = primecortex_tools::web_browser_key_fast(
                                    &id, kind, key, code, text, key_code, mods,
                                )
                                .await;
                            }
                            Some("insert_text") => {
                                if let Some(t) = val["text"].as_str() {
                                    let _ = primecortex_tools::web_browser_key_fast(
                                        &id,
                                        "insert_text",
                                        None,
                                        None,
                                        Some(t),
                                        0,
                                        0,
                                    )
                                    .await;
                                }
                            }
                            Some("navigate") => {
                                if let Some(u) = val["url"].as_str() {
                                    let _ = primecortex_tools::web_browser_navigate(&id, u).await;
                                }
                            }
                            Some("action") => {
                                if let Some(a) = val["action"].as_str() {
                                    let _ = primecortex_tools::web_browser_action(&id, a).await;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        send_task.abort();
    }))
}

pub(crate) async fn close_browser_session_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let closed = primecortex_tools::web_browser_close(&id)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "closed": closed })))
}

pub(crate) async fn list_browser_tabs_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_tabs(&id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

pub(crate) fn default_browser_id() -> String {
    "shared".to_owned()
}

#[derive(Deserialize)]
pub(crate) struct NewBrowserTabReq {
    #[serde(default = "default_browser_id")]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) url: Option<String>,
}

pub(crate) async fn new_browser_tab_handler(
    Json(body): Json<NewBrowserTabReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_new_tab(&body.id, body.url.as_deref())
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

#[derive(Deserialize)]
pub(crate) struct BrowserTabIdReq {
    #[serde(default = "default_browser_id")]
    pub(crate) id: String,
    pub(crate) target_id: String,
}

pub(crate) async fn switch_browser_tab_handler(
    Json(body): Json<BrowserTabIdReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_switch_tab(&body.id, &body.target_id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

pub(crate) async fn close_browser_tab_handler(
    Json(body): Json<BrowserTabIdReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_close_tab(&body.id, &body.target_id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WEB-8: only single-segment ids may name a profile dir.
    #[test]
    fn browser_session_id_validation() {
        assert!(valid_browser_session_id("shared"));
        assert!(valid_browser_session_id("session-1_a"));
        assert!(valid_browser_session_id(&"x".repeat(64)));
        assert!(!valid_browser_session_id(""));
        assert!(!valid_browser_session_id("../../x"));
        assert!(!valid_browser_session_id("a/b"));
        assert!(!valid_browser_session_id(".."));
        assert!(!valid_browser_session_id("with space"));
        assert!(!valid_browser_session_id(&"x".repeat(65)));
    }
}
