//! ACP wire events emitted to the host (Dirigent).

use serde::{Deserialize, Serialize};

/// One ACP notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpEvent {
    /// Session became idle/active.
    SessionState {
        /// Session id.
        session_id: String,
        /// New state label (`running`, `idle`, ...).
        state: String,
    },
    /// Assistant text chunk.
    AssistantText {
        /// Session id.
        session_id: String,
        /// Chunk text.
        text: String,
    },
    /// Tool call started.
    ToolStarted {
        /// Session id.
        session_id: String,
        /// Tool name.
        tool: String,
    },
    /// Tool call finished.
    ToolFinished {
        /// Session id.
        session_id: String,
        /// Tool name.
        tool: String,
        /// Whether it failed.
        is_error: bool,
    },
    /// Human approval is required before a gated tool may run.
    ///
    /// Emitted when the agent hits a `requires_approval` tool; the host
    /// answers via the permission handler (see
    /// [`crate::PermissionHandler`]) before the tool runs.
    ApprovalRequested {
        /// Session id.
        session_id: String,
        /// Tool name.
        tool: String,
        /// JSON arguments awaiting approval.
        arguments: serde_json::Value,
    },
    /// A running turn was cancelled by the host (`session/cancel`).
    SessionCancelled {
        /// Session id whose turn was cancelled.
        session_id: String,
    },
}
