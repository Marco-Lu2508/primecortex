//! Proactive inbox handlers (autonomous agent notifications).

use super::*;

// ---------------------------------------------------------------------------
// Proactive Inbox API ("Dot"-style autonomous agent notifications)
// ---------------------------------------------------------------------------

pub(crate) async fn list_inbox_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let messages = state.inbox.list(false);
    let unread = state.inbox.unread_count();
    Json(serde_json::json!({
        "unread": unread,
        "messages": messages,
    }))
}

#[derive(Deserialize)]
pub(crate) struct PushInboxBody {
    pub(crate) title: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) priority: Option<String>,
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) action_prompt: Option<String>,
}

pub(crate) async fn push_inbox_handler(
    State(state): State<Arc<WebState>>,
    Json(req): Json<PushInboxBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let msg = state
        .inbox
        .push(
            req.title,
            req.body,
            req.priority.as_deref().unwrap_or("info"),
            req.source.as_deref().unwrap_or("watcher"),
            req.action_prompt,
            None,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "message": msg })))
}

pub(crate) async fn read_inbox_item_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Json<serde_json::Value> {
    let ok = state.inbox.mark_read(&id).unwrap_or(false);
    Json(serde_json::json!({ "ok": ok, "unread": state.inbox.unread_count() }))
}

pub(crate) async fn read_all_inbox_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let marked = state.inbox.mark_all_read().unwrap_or(0);
    Json(serde_json::json!({ "ok": true, "marked": marked, "unread": 0 }))
}

pub(crate) async fn delete_inbox_item_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Json<serde_json::Value> {
    let removed = state.inbox.delete(&id).unwrap_or(false);
    Json(serde_json::json!({ "ok": removed, "unread": state.inbox.unread_count() }))
}

pub(crate) async fn inbox_stream_handler(State(state): State<Arc<WebState>>) -> Response {
    let rx = state.inbox.subscribe();
    let stream = futures::stream::unfold(rx, |mut brx| async move {
        loop {
            match brx.recv().await {
                Ok(msg) => {
                    let data = serde_json::to_string(&msg).unwrap_or_else(|_| "{}".into());
                    let frame = format!("event: inbox\ndata: {data}\n\n");
                    return Some((Ok::<_, std::convert::Infallible>(frame), brx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
