//! Tool-result vision payload handling (stale-frame pruning + native media promotion).

use primecortex_types::{ContentPart, Message, Role};

/// Strip `_vision_image_data_url` from all older `Role::Tool` messages in `history`,
/// keeping at most the single newest screenshot so RAM, compaction estimates, and
/// multi-step browser sessions never bloat with hundreds of stale base64 frames.
pub(super) fn prune_old_tool_vision_urls(history: &mut [Message]) {
    let mut last_idx: Option<usize> = None;
    for (idx, m) in history.iter().enumerate() {
        if m.role == Role::Tool
            && m.content.iter().any(|p| {
                matches!(
                    p,
                    ContentPart::ToolResult { content, .. }
                        if content
                            .get("_vision_image_data_url")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| s.starts_with("data:image/"))
                )
            })
        {
            last_idx = Some(idx);
        }
    }
    let Some(keep) = last_idx else {
        return;
    };
    for (idx, m) in history.iter_mut().enumerate() {
        if idx == keep || m.role != Role::Tool {
            continue;
        }
        for part in &mut m.content {
            if let ContentPart::ToolResult { content, .. } = part
                && let Some(obj) = content.as_object_mut()
                && obj.remove("_vision_image_data_url").is_some()
            {
                obj.insert("vision_attached".to_owned(), serde_json::json!(true));
            }
        }
    }
}

/// Convert the single latest tool-attached `_vision_image_data_url` in `messages` into a native
/// multimodal `ContentPart::Media` user message right after its tool-result batch, and strip
/// `_vision_image_data_url` from all tool results so every provider wire gets clean native vision.
pub(super) fn promote_latest_tool_vision_to_media(messages: &mut Vec<Message>) {
    let mut vision_positions: Vec<(usize, String)> = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        if m.role != Role::Tool {
            continue;
        }
        for part in &m.content {
            if let ContentPart::ToolResult { content, .. } = part
                && let Some(url) = content
                    .get("_vision_image_data_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.starts_with("data:image/"))
            {
                vision_positions.push((idx, url.to_owned()));
            }
        }
    }
    if vision_positions.is_empty() {
        return;
    }
    let Some((keep_idx, keep_url)) = vision_positions.pop() else {
        return;
    };
    for m in messages.iter_mut() {
        if m.role != Role::Tool {
            continue;
        }
        for part in &mut m.content {
            if let ContentPart::ToolResult { content, .. } = part
                && let Some(obj) = content.as_object_mut()
                && obj.remove("_vision_image_data_url").is_some()
            {
                obj.insert("vision_attached".to_owned(), serde_json::json!(true));
            }
        }
    }
    if let Some((header, b64)) = keep_url.split_once(";base64,")
        && let Some(mime) = header.strip_prefix("data:")
    {
        let mut insert_at = keep_idx + 1;
        while insert_at < messages.len() && messages[insert_at].role == Role::Tool {
            insert_at += 1;
        }
        let media_msg = Message::user_with_parts(vec![
            ContentPart::Text {
                text: "[Latest browser screenshot attached — inspect visually for colors, marks, graphs, or layout.]".to_owned(),
            },
            ContentPart::Media {
                mime_type: mime.to_owned(),
                data_base64: b64.to_owned(),
                filename: Some("browser-screenshot.jpg".to_owned()),
            },
        ]);
        messages.insert(insert_at, media_msg);
    }
}
