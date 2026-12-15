//! Transcript media policy (E19): what happens to
//! [`ContentPart::Media`] payloads when a transcript is persisted.
//!
//! Media parts carry standard base64 payloads inline. Persisting
//! them whole keeps bulk binary data (images, documents, audio,
//! video) in every transcript copy at rest. Under
//! [`MediaPolicy::Strip`] the stored form replaces each media part
//! with a text placeholder:
//!
//! `[media stripped: {mime} · {filename or "file"} · {bytes} bytes · sha256:{first16hex}]`
//!
//! The byte count is the decoded-length estimate from the base64
//! string length and `=` padding (`len / 4 * 3 - padding`, plus the
//! final partial group for unpadded input) — no decode allocation.
//! The digest is SHA-256 over the base64 STRING bytes (not the
//! decoded bytes), truncated to the first 16 hex chars; that choice
//! avoids a decode while still identifying the exact stored payload
//! text. It is a fingerprint of the payload text, not of the decoded
//! media.
//!
//! Consequences, by design: a session saved under `Strip` shows the
//! placeholder text on resume/fork — the media bytes are gone and
//! cannot be recovered from the store. `message_search_text` indexes
//! the placeholder (the word "stripped", mime and filename in the
//! placeholder text) instead of the original filename/mime fields.
//! Stripping happens only on the stored copy in
//! `SessionStore::save_inner`; the caller's in-memory history is
//! never mutated, and because a placeholder is plain text, stripping
//! is idempotent across saves of the same history.

use primecortex_types::{ContentPart, Message};
use sha2::{Digest, Sha256};

use super::api::SessionStore;

/// Whether media payloads are persisted in transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaPolicy {
    /// Persist media parts unchanged (the default for
    /// `SessionStore::in_memory()` and existing `open` callers).
    #[default]
    Keep,
    /// Replace media parts with text placeholders at save time.
    Strip,
}

impl SessionStore {
    /// Set the media policy applied by future saves on this store.
    ///
    /// Additive builder-style setter: `open` signatures are
    /// unchanged and the default stays [`MediaPolicy::Keep`], so
    /// existing callers keep today's behaviour unless they opt in.
    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = policy;
        self
    }
}

/// Decoded byte-length estimate for a base64 string, computed from
/// length and trailing `=` padding only (no decode allocation).
/// Each full 4-char group decodes to 3 bytes minus padding; a final
/// unpadded partial group of 2 chars yields 1 byte and of 3 chars
/// yields 2 bytes.
fn decoded_len_estimate(data_base64: &str) -> usize {
    let len = data_base64.len();
    let padding = data_base64.bytes().rev().take_while(|b| *b == b'=').count();
    let full_groups = len / 4;
    let remainder = len % 4;
    let partial = match remainder {
        2 => 1,
        3 => 2,
        _ => 0,
    };
    (full_groups * 3)
        .saturating_add(partial)
        .saturating_sub(padding)
}

/// First 16 hex chars of the SHA-256 of the base64 string bytes.
fn base64_digest_prefix(data_base64: &str) -> String {
    let digest = Sha256::digest(data_base64.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Placeholder text stored in place of one media part.
fn media_placeholder(mime_type: &str, filename: Option<&str>, data_base64: &str) -> String {
    let name = filename.filter(|name| !name.is_empty()).unwrap_or("file");
    let bytes = decoded_len_estimate(data_base64);
    let digest = base64_digest_prefix(data_base64);
    format!("[media stripped: {mime_type} · {name} · {bytes} bytes · sha256:{digest}]")
}

/// Clone `messages`, replacing every media part with its placeholder
/// text part (see module docs). Roles, order and non-media parts are
/// untouched; the input is never mutated.
///
/// CORE-15: browser screenshots ride in history as
/// `_vision_image_data_url` inside ToolResult JSON (and the vision
/// pruner keeps the NEWEST one), so ToolResult object content gets
/// the same treatment: the data URL is removed and replaced by a
/// `vision_image_data_url_stripped: true` marker. Without this a
/// Strip-policy store persisted the latest full base64 frame at
/// rest on every save.
#[must_use]
pub fn strip_media_for_storage(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            let content = message
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Media {
                        mime_type,
                        data_base64,
                        filename,
                    } => ContentPart::Text {
                        text: media_placeholder(mime_type, filename.as_deref(), data_base64),
                    },
                    ContentPart::ToolResult {
                        tool_call_id,
                        name,
                        content,
                        is_error,
                    } => {
                        let mut cleaned = content.clone();
                        if let Some(obj) = cleaned.as_object_mut()
                            && obj.remove("_vision_image_data_url").is_some()
                        {
                            obj.insert(
                                "vision_image_data_url_stripped".to_owned(),
                                serde_json::Value::Bool(true),
                            );
                        }
                        ContentPart::ToolResult {
                            tool_call_id: tool_call_id.clone(),
                            name: name.clone(),
                            content: cleaned,
                            is_error: *is_error,
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            Message {
                role: message.role,
                content,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::Role;

    /// Synthetic payload (alphabet bytes, one padding char): 84
    /// base64 chars decode to 62 bytes; SHA-256 of the string starts
    /// `4cd9b5ccaa6ec2f1`.
    const PAYLOAD: &str =
        "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0NTY3ODk=";

    fn media_message() -> Message {
        Message::user_with_parts(vec![
            ContentPart::Text {
                text: "before".into(),
            },
            ContentPart::Media {
                mime_type: "image/png".into(),
                data_base64: PAYLOAD.into(),
                filename: Some("shot.png".into()),
            },
            ContentPart::Text {
                text: "after".into(),
            },
        ])
    }

    #[test]
    fn strip_replaces_media_with_placeholder_and_keeps_rest() {
        let input = vec![media_message(), Message::user("plain")];
        let stripped = strip_media_for_storage(&input);
        assert_eq!(stripped.len(), 2);
        assert_eq!(stripped[0].role, Role::User);
        assert_eq!(
            stripped[0].content[1],
            ContentPart::Text {
                text: "[media stripped: image/png · shot.png · 62 bytes · sha256:4cd9b5ccaa6ec2f1]"
                    .into(),
            }
        );
        assert_eq!(stripped[0].content[0], input[0].content[0]);
        assert_eq!(stripped[0].content[2], input[0].content[2]);
        assert_eq!(stripped[1], input[1], "non-media messages untouched");
        assert!(
            matches!(input[0].content[1], ContentPart::Media { .. }),
            "input history must not be mutated"
        );
    }

    #[test]
    fn strip_uses_file_placeholder_without_filename() {
        let message = Message::user_with_parts(vec![ContentPart::Media {
            mime_type: "application/pdf".into(),
            data_base64: "QUJD".into(),
            filename: None,
        }]);
        let stripped = strip_media_for_storage(&[message]);
        assert_eq!(
            stripped[0].content[0],
            ContentPart::Text {
                text:
                    "[media stripped: application/pdf · file · 3 bytes · sha256:d9cae0dbdbf078b2]"
                        .into(),
            }
        );
    }

    #[test]
    fn decoded_len_estimate_covers_padding_variants() {
        assert_eq!(decoded_len_estimate(""), 0);
        assert_eq!(decoded_len_estimate("QQ=="), 1);
        assert_eq!(decoded_len_estimate("QUE="), 2);
        assert_eq!(decoded_len_estimate("QUJD"), 3);
        assert_eq!(decoded_len_estimate(PAYLOAD), 62);
    }

    #[test]
    fn strip_is_idempotent() {
        let once = strip_media_for_storage(&[media_message()]);
        let twice = strip_media_for_storage(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn strip_removes_vision_data_url_from_tool_result_json() {
        // CORE-15 regression: browser screenshots ride as
        // `_vision_image_data_url` in ToolResult JSON; Strip must
        // remove the base64 frame from stored transcripts too.
        let frame = format!("data:image/png;base64,{PAYLOAD}");
        let msg = Message {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: "c1".to_owned(),
                name: "browser.cua".to_owned(),
                content: serde_json::json!({
                    "_vision_image_data_url": frame,
                    "verdict": "clicked",
                }),
                is_error: false,
            }],
        };
        let out = strip_media_for_storage(&[msg]);
        let rendered = serde_json::to_string(&out).expect("render");
        assert!(
            !rendered.contains(PAYLOAD),
            "base64 frame must not persist: {rendered}"
        );
        assert!(
            !rendered.contains("_vision_image_data_url\":"),
            "data-url key removed (marker key differs): {rendered}"
        );
        assert!(
            rendered.contains("vision_image_data_url_stripped"),
            "{rendered}"
        );
        assert!(
            rendered.contains("clicked"),
            "other keys survive: {rendered}"
        );
        assert_eq!(strip_media_for_storage(&out), out, "idempotent");
    }
}
