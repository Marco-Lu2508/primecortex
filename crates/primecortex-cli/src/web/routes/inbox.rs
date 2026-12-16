//! Proactive inbox handlers (autonomous agent notifications).

use super::*;

/// Default inbox preview length in chars (`600`, before the
/// `PRIMECORTEX_INBOX_PREVIEW_CHARS` env override and clamping).
pub(crate) const INBOX_PREVIEW_CHARS: usize = 600;

/// Effective inbox preview length: `PRIMECORTEX_INBOX_PREVIEW_CHARS`
/// clamped to `80..=4000`, default [`INBOX_PREVIEW_CHARS`]. Stored
/// inbox bodies are always complete; only previews use this.
#[must_use]
pub(crate) fn inbox_preview_chars() -> usize {
    let raw = std::env::var("PRIMECORTEX_INBOX_PREVIEW_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(INBOX_PREVIEW_CHARS);
    clamp_inbox_preview_chars(raw)
}

/// Clamp a preview-length candidate to `80..=4000`.
#[must_use]
pub(crate) const fn clamp_inbox_preview_chars(value: usize) -> usize {
    if value < 80 {
        80
    } else if value > 4000 {
        4000
    } else {
        value
    }
}

/// Word-boundary preview of a complete inbox body.
#[must_use]
pub(crate) fn inbox_preview(body: &str) -> String {
    primecortex_types::truncate_preview(body, inbox_preview_chars())
}

/// Serialize one inbox message for the API: the full `body` plus
/// `preview`/`body_preview` (same word-boundary preview) so clients
/// can show the preview and expand to the complete text.
pub(crate) fn inbox_message_json(msg: &primecortex_orchestrate::InboxMessage) -> serde_json::Value {
    let mut out = serde_json::to_value(msg).unwrap_or_else(|_| serde_json::json!({}));
    let preview = inbox_preview(&msg.body);
    out["preview"] = serde_json::json!(preview);
    out["body_preview"] = serde_json::json!(preview);
    out
}

// ---------------------------------------------------------------------------
// Proactive Inbox API ("Dot"-style autonomous agent notifications)
// ---------------------------------------------------------------------------

pub(crate) async fn list_inbox_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let messages: Vec<serde_json::Value> = state
        .inbox
        .list(false)
        .iter()
        .map(inbox_message_json)
        .collect();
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
    Ok(Json(
        serde_json::json!({ "ok": true, "message": inbox_message_json(&msg) }),
    ))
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
                    let data = serde_json::to_string(&inbox_message_json(&msg))
                        .unwrap_or_else(|_| "{}".into());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_preview_chars_clamped() {
        assert_eq!(clamp_inbox_preview_chars(0), 80);
        assert_eq!(clamp_inbox_preview_chars(79), 80);
        assert_eq!(clamp_inbox_preview_chars(80), 80);
        assert_eq!(clamp_inbox_preview_chars(600), 600);
        assert_eq!(clamp_inbox_preview_chars(4000), 4000);
        assert_eq!(clamp_inbox_preview_chars(999_999), 4000);
        assert_eq!(INBOX_PREVIEW_CHARS, 600);
    }

    #[test]
    fn stored_inbox_body_is_complete_and_preview_is_bounded() {
        // 5,000 chars of whole words (no leading/trailing space, so
        // the store's trim does not change the length).
        let body = format!("{}wordx", "word ".repeat(999));
        assert_eq!(body.chars().count(), 5000);
        let store = primecortex_orchestrate::InboxStore::in_memory();
        let msg = store
            .push("Long team update", &body, "info", "team", None, None)
            .expect("push long body");
        let stored = store.list(false);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].body.chars().count(), 5000);
        assert_eq!(stored[0].body, body);

        let json = inbox_message_json(&msg);
        assert_eq!(json["body"].as_str().expect("body").chars().count(), 5000);
        let preview = json["preview"].as_str().expect("preview");
        assert_eq!(json["body_preview"].as_str(), Some(preview));
        assert!(
            preview.chars().count() <= inbox_preview_chars(),
            "preview {} chars exceeds limit {}",
            preview.chars().count(),
            inbox_preview_chars()
        );
        assert!(
            preview.ends_with('…'),
            "preview must end with ellipsis: {preview:?}"
        );
        let stem = preview.trim_end_matches('…');
        assert!(body.starts_with(stem), "preview stem must be a body prefix");
        assert!(
            stem.ends_with("word"),
            "preview must end at a word boundary, stem tail: {:?}",
            // SAFETY-UTF8: `stem` is ASCII-built in this test (or cut
            // via char-aware path); floor the tail index to a boundary.
            primecortex_types::text::truncate_bytes(
                {
                    #[allow(clippy::string_slice)]
                    &stem[primecortex_types::text::floor_char_boundary(
                        stem,
                        stem.len().saturating_sub(12),
                    )..]
                },
                12
            )
        );
    }
}
