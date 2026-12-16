//! Shared transient-vision-blob stripping for session sinks (E19).
//!
//! Browser screenshots ride in history as `_vision_image_data_url`
//! inside ToolResult JSON, and the vision pruner keeps the newest
//! one in the durable history during a turn. That data URL is
//! transient turn-local state (the next turn re-promotes it to a
//! native media part from the same history), but persisting it
//! verbatim stores ~100 KB+ of base64 per screenshot at rest.
//!
//! Every CLI-family sink — web, TUI, and the headless `run` sink —
//! runs its history through [`strip_transient_vision_blobs`] before
//! saving, so the stored form carries `vision_attached: true`
//! instead of the blob. This is the one shared implementation; the
//! web sink used to inline its own copy.

use primecortex_types::{ContentPart, Message, Role};

/// Strip the blob from one ToolResult content value in place:
/// removes `_vision_image_data_url` from an object value and
/// inserts the `vision_attached: true` marker. Returns whether a
/// blob was removed. Non-object values are untouched.
pub fn strip_vision_blob_from_value(content: &mut serde_json::Value) -> bool {
    if let Some(obj) = content.as_object_mut()
        && obj.remove("_vision_image_data_url").is_some()
    {
        obj.insert("vision_attached".to_owned(), serde_json::json!(true));
        true
    } else {
        false
    }
}

/// Clone `history`, removing `_vision_image_data_url` from every
/// ToolResult object in `Role::Tool` messages and inserting a
/// `vision_attached: true` marker in its place. All other parts,
/// roles and keys are untouched; the input is never mutated, and
/// stripping is idempotent. Non-object ToolResult content and
/// non-Tool messages are passed through unchanged.
#[must_use]
pub fn strip_transient_vision_blobs(history: &[Message]) -> Vec<Message> {
    history
        .iter()
        .map(|m| {
            if m.role != Role::Tool {
                return m.clone();
            }
            let mut cloned = m.clone();
            for part in &mut cloned.content {
                if let ContentPart::ToolResult { content, .. } = part {
                    strip_vision_blob_from_value(content);
                }
            }
            cloned
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_with_blob() -> Vec<Message> {
        vec![
            Message::user("look at this"),
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "browser.open".into(),
                    content: serde_json::json!({
                        "verdict": "done",
                        "_vision_image_data_url": "data:image/png;base64,QUJD".repeat(8),
                        "nested": {"keep": [1, 2]},
                    }),
                    is_error: false,
                }],
            },
        ]
    }

    #[test]
    fn strips_blob_and_marks_vision_attached() {
        let input = history_with_blob();
        let out = strip_transient_vision_blobs(&input);
        let rendered = serde_json::to_string(&out).expect("render");
        assert!(!rendered.contains("_vision_image_data_url"), "{rendered}");
        assert!(!rendered.contains("QUJDQUJD"), "{rendered}");
        assert!(rendered.contains("\"vision_attached\":true"), "{rendered}");
        assert!(rendered.contains("\"verdict\":\"done\""), "{rendered}");
        assert!(rendered.contains("\"keep\":[1,2]"), "{rendered}");
        // Input untouched (callers keep the live history for the
        // next turn's vision promotion).
        let original = serde_json::to_string(&input).expect("render input");
        assert!(original.contains("_vision_image_data_url"), "{original}");
        // Idempotent: stripping the stripped form changes nothing.
        assert_eq!(strip_transient_vision_blobs(&out), out);
    }

    #[test]
    fn non_tool_and_blob_free_histories_pass_through() {
        let plain = vec![
            Message::user("hi"),
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text {
                    text: "hello".into(),
                }],
            },
        ];
        assert_eq!(strip_transient_vision_blobs(&plain), plain);
        // A user message carrying the key name as text is data, not
        // a ToolResult blob: untouched.
        let user_text = vec![Message::user("what is _vision_image_data_url?")];
        assert_eq!(strip_transient_vision_blobs(&user_text), user_text);
    }

    #[test]
    fn tui_transcript_lines_never_print_the_blob() {
        // E19 print path: an unpaired ToolResult renders its
        // content through `messages_to_lines`; the blob head must
        // not reach the terminal even truncated.
        let history = history_with_blob();
        let lines = crate::tui::state::messages_to_lines(&history);
        let rendered = format!("{lines:?}");
        assert!(!rendered.contains("_vision_image_data_url"), "{rendered}");
        assert!(!rendered.contains("QUJDQUJD"), "{rendered}");
        assert!(rendered.contains("vision_attached"), "{rendered}");
    }
}
