//! Proactive run records.

use serde::{Deserialize, Serialize};

/// What woke a proactive run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveRunTrigger {
    Manual,
    Ticker,
    Cron,
    Event,
}

/// Outcome of a proactive run record.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveRunOutcome {
    Cards,
    None,
    SkippedBudget,
    Error,
    SkippedQuiet,
    SkippedPaused,
}

/// One persisted proactive run (capped, oldest dropped).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProactiveRunRecord {
    pub run_id: String,
    pub responsibility_id: String,
    pub trigger: ProactiveRunTrigger,
    pub outcome: ProactiveRunOutcome,
    /// Tokens held for this run; `0` when the budget gate denied the hold.
    pub tokens_reserved: u64,
    /// Provider-reported tokens; `None` = unreported (reservation stands).
    pub tokens_actual: Option<u64>,
    /// Model actually used; `""` when nothing ran.
    pub model: String,
    pub started_unix: i64,
    pub finished_unix: i64,
    #[serde(default)]
    pub cards_created: usize,
}
