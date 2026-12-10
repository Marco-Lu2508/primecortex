//! Tool contract types: definition, invocation and result.

use serde::{Deserialize, Serialize};

/// Static description of a tool, sent to the provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Tool name, e.g. `fs.read`.
    pub name: String,
    /// One-sentence human description shown to the model.
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: serde_json::Value,
    /// Whether this tool needs human approval before running.
    #[serde(default)]
    pub requires_approval: bool,
    /// Whether this tool mutates the workspace (writes files, commits).
    /// The agent loop snapshots affected paths (checkpoints) before
    /// dispatching tools that set this. Default `false` (read-only);
    /// only `fs.write`/`fs.edit` and `git.commit` set it today.
    #[serde(default)]
    pub mutates: bool,
}

/// A validated request to run a tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Call id (matches `ContentPart::ToolCall`).
    pub id: String,
    /// Tool name.
    pub name: String,
    /// JSON arguments.
    pub arguments: serde_json::Value,
}

/// Outcome of a tool run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// JSON payload returned to the model.
    pub content: serde_json::Value,
    /// Whether the run failed (payload is then an error object).
    pub is_error: bool,
}

impl ToolOutput {
    /// Successful output wrapping a JSON value.
    pub fn ok(content: serde_json::Value) -> Self {
        Self {
            content,
            is_error: false,
        }
    }

    /// Failed output wrapping a message.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: serde_json::json!({ "error": message.into() }),
            is_error: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_defaults_no_approval() {
        let d: ToolDefinition = serde_json::from_value(serde_json::json!({
            "name": "fs.read", "description": "read a file", "parameters": {"type": "object"}
        }))
        .expect("definition parses");
        assert!(!d.requires_approval);
    }
}
