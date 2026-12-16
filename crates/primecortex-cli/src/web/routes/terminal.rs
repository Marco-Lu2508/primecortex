//! Terminal session handlers (PTY sessions over HTTP/WS).

use super::*;

pub(crate) async fn list_terminal_sessions_handler()
-> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sessions = primecortex_tools::web_list_sessions().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "sessions": sessions })))
}

#[derive(Deserialize)]
pub(crate) struct OpenTerminalBody {
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
}

pub(crate) async fn open_terminal_session_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = body.id.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        // FIXED (T50): was `&uuid[..6]` — UUID hex is ASCII, but keep
        // the cut boundary-safe via the shared helper.
        format!(
            "term-{}",
            primecortex_types::text::truncate_bytes(
                uuid::Uuid::new_v4().to_string().as_str(),
                6
            )
        )
    });
    let info = primecortex_tools::web_open_session(
        std::path::Path::new(&state.cwd),
        &id,
        body.cwd.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "session": info })))
}

#[derive(Deserialize)]
pub(crate) struct WriteTerminalBody {
    pub(crate) id: String,
    pub(crate) input: String,
}

pub(crate) async fn write_terminal_session_handler(
    Json(body): Json<WriteTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let bytes = primecortex_tools::web_write_session(&body.id, &body.input)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "bytes": bytes })))
}

#[derive(Deserialize)]
pub(crate) struct ReadTerminalBody {
    pub(crate) id: String,
    #[serde(default = "default_term_wait")]
    pub(crate) wait_ms: u64,
}

pub(crate) const fn default_term_wait() -> u64 {
    250
}

pub(crate) async fn read_terminal_session_handler(
    Json(body): Json<ReadTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let (output, alive, exit_code) = primecortex_tools::web_read_session(&body.id, body.wait_ms)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "output": output,
        "alive": alive,
        "exit_code": exit_code,
    })))
}

#[derive(Deserialize)]
pub(crate) struct ResizeTerminalBody {
    pub(crate) id: String,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
}

pub(crate) async fn resize_terminal_session_handler(
    Json(body): Json<ResizeTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_resize_session(&body.id, body.cols, body.rows)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub(crate) async fn ws_terminal_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    validate_ws_origin(&state, &headers).await?;
    let (initial, mut rx) = primecortex_tools::web_subscribe_session(&id)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        if !initial.is_empty() {
            let payload = serde_json::json!({ "type": "snapshot", "data": initial }).to_string();
            let _ = sender.send(Message::Text(payload.into())).await;
        }
        let send_task = tokio::spawn(async move {
            while let Ok(chunk) = rx.recv().await {
                let payload = serde_json::json!({ "type": "output", "data": chunk }).to_string();
                if sender.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(txt) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match val.get("type").and_then(|v| v.as_str()) {
                            Some("input") => {
                                if let Some(data) = val.get("data").and_then(|v| v.as_str()) {
                                    let _ = primecortex_tools::web_write_session(&id, data);
                                }
                            }
                            Some("resize") => {
                                if let (Some(c), Some(r)) = (
                                    val.get("cols").and_then(|v| v.as_u64()),
                                    val.get("rows").and_then(|v| v.as_u64()),
                                ) {
                                    let _ = primecortex_tools::web_resize_session(
                                        &id,
                                        u16::try_from(c).unwrap_or(120),
                                        u16::try_from(r).unwrap_or(30),
                                    );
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

pub(crate) async fn kill_terminal_session_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let killed = primecortex_tools::web_kill_session(&id)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "killed": killed })))
}
