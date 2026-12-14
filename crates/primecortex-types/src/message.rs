//! Message and content-part types exchanged with providers and tools.

use serde::{Deserialize, Serialize};

/// Who produced a message in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// System/developer instructions.
    System,
    /// The human user.
    User,
    /// The model.
    Assistant,
    /// Tool result fed back to the model.
    Tool,
}

/// One content fragment of a [`Message`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text.
    Text {
        /// The text payload.
        text: String,
    },
    /// A model tool invocation.
    ToolCall {
        /// Stable id generated for this call.
        id: String,
        /// Tool name, e.g. `fs.read`.
        name: String,
        /// JSON arguments.
        arguments: serde_json::Value,
    },
    /// Result of a tool invocation.
    ToolResult {
        /// Id of the [`ContentPart::ToolCall`] this answers.
        tool_call_id: String,
        /// Tool name, echoed for convenience.
        name: String,
        /// JSON result payload.
        content: serde_json::Value,
        /// Whether the tool reported failure.
        is_error: bool,
    },
    /// Model reasoning/thinking (kept when the provider exposes it).
    Thinking {
        /// Reasoning text (may be empty for signed blocks).
        text: String,
    },
    /// Opaque provider thought signature (e.g. Gemini 3/4 `thoughtSignature`),
    /// preserved across turns and re-attached to its exact `functionCall` or text/thought part.
    ThoughtSignature {
        /// Base64/opaque signature string returned by the provider.
        signature: String,
        /// When `Some(id)`, binds this signature to the matching `ContentPart::ToolCall { id }`.
        /// When `None`, binds to the preceding text/thought part in the same assistant turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    /// Native multimodal binary attachment (image, PDF, audio, or video) passed directly
    /// to capable providers (`inlineData`, `image`/`document`, `image_url`, `input_image`/`input_file`).
    Media {
        /// IANA MIME type, e.g. `image/png`, `application/pdf`, `audio/mpeg`, `video/mp4`.
        mime_type: String,
        /// Standard base64-encoded payload (without `data:...;base64,` prefix).
        data_base64: String,
        /// Optional original filename shown in UI cards and sent to file-aware wires (e.g. Responses `input_file`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
}

/// A single message in a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Author role.
    pub role: Role,
    /// Ordered content fragments.
    pub content: Vec<ContentPart>,
}

impl Message {
    /// A plain user text message.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// A user message carrying arbitrary ordered content parts (text + native media attachments).
    #[must_use]
    pub fn user_with_parts(content: Vec<ContentPart>) -> Self {
        Self {
            role: Role::User,
            content,
        }
    }

    /// A plain system text message.
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// Concatenated text of all [`ContentPart::Text`] fragments.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for part in &self.content {
            if let ContentPart::Text { text } = part {
                out.push_str(text);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_message_round_trips() {
        let m = Message::user("hello primecortex");
        assert_eq!(m.role, Role::User);
        assert_eq!(m.plain_text(), "hello primecortex");
        let json = serde_json::to_string(&m).expect("serialize");
        let back: Message = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, m);
    }
}
