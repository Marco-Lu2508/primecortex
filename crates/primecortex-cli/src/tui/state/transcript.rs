//! Transcript rendering helpers: history -> lines, JSON compaction.

use super::*;

pub(crate) fn byte_index_of_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte, _)| byte)
}

#[must_use]
pub fn messages_to_lines(messages: &[Message]) -> Vec<TranscriptLine> {
    use primecortex_types::{ContentPart, Role};
    let mut lines = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::User(text));
                }
            }
            Role::Assistant => {
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => {
                            lines.push(TranscriptLine::Assistant(text.clone()));
                        }
                        ContentPart::ToolCall {
                            name, arguments, ..
                        } => {
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: "ok".to_owned(),
                                args: compact_json(arguments),
                            });
                        }
                        ContentPart::Thinking { text } => {
                            if !text.trim().is_empty() {
                                lines.push(TranscriptLine::Thinking(text.clone()));
                            }
                        }
                        ContentPart::ToolResult { .. }
                        | ContentPart::Media { .. }
                        | ContentPart::ThoughtSignature { .. } => {}
                    }
                }
            }
            Role::Tool => {
                for part in &message.content {
                    if let ContentPart::ToolResult {
                        name,
                        is_error,
                        content,
                        ..
                    } = part
                    {
                        let status = if *is_error { "error" } else { "ok" };
                        let mut paired = false;
                        for line in lines.iter_mut().rev() {
                            if let TranscriptLine::Tool {
                                name: n, status: s, ..
                            } = line
                                && *n == *name
                                && s == "ok"
                            {
                                *s = status.to_owned();
                                paired = true;
                                break;
                            }
                        }
                        if !paired {
                            // E19: never print a transient vision
                            // blob (shared strip helper); the
                            // 80-char cap alone would leak its head.
                            let mut shown = content.clone();
                            crate::strip_vision_blob_from_value(&mut shown);
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: status.to_owned(),
                                args: compact_json(&shown),
                            });
                        }
                    }
                }
            }
            Role::System => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::System(text));
                }
            }
        }
    }
    lines
}

#[must_use]
pub fn compact_json(value: &serde_json::Value) -> String {
    match value.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => command.to_owned(),
        None => {
            let text = value.to_string();
            text.chars().take(80).collect()
        }
    }
}
