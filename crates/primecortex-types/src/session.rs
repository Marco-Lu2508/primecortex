//! Session identity and lifecycle types.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Stable session identifier.
pub type SessionId = Uuid;

/// Lifecycle state of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Created, no turn has run yet.
    Draft,
    /// A turn is executing right now.
    Running,
    /// Waiting for a human answer (question, permission, ...).
    AwaitingInput,
    /// Turn finished cleanly; the session can continue.
    Idle,
    /// The agent reported failure.
    Failed,
    /// Permanently closed.
    Closed,
}

impl SessionState {
    /// Short human label for UIs and telemetry strip pills.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Draft => "Draft",
            Self::Running => "Running",
            Self::AwaitingInput => "Needs input",
            Self::Idle => "Idle",
            Self::Failed => "Failed",
            Self::Closed => "Closed",
        }
    }

    /// Whether a new user turn may start in this state.
    #[must_use]
    pub const fn accepts_turn(self) -> bool {
        matches!(self, Self::Draft | Self::Idle | Self::AwaitingInput)
    }
}

/// One conversation session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// Session id.
    pub id: SessionId,
    /// Human title (auto-derived from the first user message when unset).
    pub title: Option<String>,
    /// Lifecycle state.
    pub state: SessionState,
    /// Provider slug that owns the model, e.g. `openrouter`.
    pub provider: String,
    /// Model id, e.g. `anthropic/claude-sonnet-4`.
    pub model: String,
    /// Working directory the agent operates in.
    pub cwd: String,
    /// Creation timestamp (unix seconds).
    pub created_at: i64,
    /// Last-activity timestamp (unix seconds).
    pub updated_at: i64,
    /// Optional durable autonomy goal for this session (set by
    /// `primecortex goal "<text>"`; shown by `goal show`, removed by
    /// `goal clear`). Persisted in the session row so it survives
    /// restarts; `None` = no goal. Additive column (schema v3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
}

impl Session {
    /// A fresh draft session with generated id and current timestamps.
    #[must_use]
    pub fn new_draft(
        provider: impl Into<String>,
        model: impl Into<String>,
        cwd: impl Into<String>,
    ) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            id: Uuid::new_v4(),
            title: None,
            state: SessionState::Draft,
            provider: provider.into(),
            model: model.into(),
            cwd: cwd.into(),
            created_at: now,
            updated_at: now,
            goal: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_accepts_first_turn() {
        let s = Session::new_draft("openrouter", "anthropic/claude-sonnet-4", "/tmp");
        assert_eq!(s.state, SessionState::Draft);
        assert!(s.state.accepts_turn());
        assert_eq!(s.model, "anthropic/claude-sonnet-4");
    }
}
