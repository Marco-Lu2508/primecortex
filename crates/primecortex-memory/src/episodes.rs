//! T57 episode keyspace: one compact episode per
//! verdict-with-feedback, workspace-scoped, in its own table
//! (`episodes`) beside `lessons`/`lesson_utility`.

use serde::{Deserialize, Serialize};

/// Episodes table name.
pub(crate) const T_EPISODES: &str = "episodes";

/// Retention default per workspace scope (T57 item 3).
pub const EPISODE_RETENTION_DEFAULT: usize = 500;

/// Outcome of the originating verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOutcome {
    /// Caller-reported (or judged) pass.
    Passed,
    /// Caller-reported (or judged) failure.
    Failed,
    /// Unknown caller outcome with feedback.
    Unknown,
}

impl EpisodeOutcome {
    /// Stable lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a stored label (lossy: unknown ⇒ `Unknown`).
    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// One stored episode (request/attempt/outcome/feedback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    /// Originating session id (idempotency key within scope).
    pub session_id: String,
    /// Workspace fingerprint scope (`fpws:<hash16>`); empty for
    /// test rows written without a resolvable cwd.
    pub workspace_scope: String,
    /// First user message, feedback prefix stripped (≤600 chars).
    pub request: String,
    /// Final answer/action text (≤600 chars).
    pub attempt: String,
    /// Caller outcome at store time.
    pub outcome: EpisodeOutcome,
    /// Reviewer-judged outcome, when known (reporting only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<bool>,
    /// External feedback text (≤1200 chars).
    pub feedback: String,
    /// Unix seconds recorded.
    pub recorded_at: i64,
    /// Per-scope sequence number (T58; `None` = pre-T58 row,
    /// backfilled lazily as oldest on read paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}
