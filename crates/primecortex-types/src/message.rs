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
