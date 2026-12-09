//! Scheduling errors.

use primecortex_types::PrimeCortexError;

/// Scheduling failure surfaced to callers.
pub type ScheduleResult<T> = std::result::Result<T, ScheduleError>;

/// Structured scheduling failures (never panics, never `unwrap`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    /// Cron expression could not be parsed.
    #[error("invalid cron expression {expr:?}: {reason}")]
    InvalidCron {
        /// Offending expression (empty for non-parse failures).
        expr: String,
        /// Human-readable reason.
        reason: String,
    },
    /// IANA zone name is unknown to the bundled tz database.
    #[error("unknown time zone {zone:?}")]
    UnknownZone {
        /// Offending zone name.
        zone: String,
    },
    /// No matching run exists within the search horizon.
    #[error("no next run within horizon for {expr:?}")]
    NoNextRun {
        /// Cron expression that yielded no run.
        expr: String,
    },
    /// Job lookup / lifecycle failure.
    #[error("job error: {0}")]
    Job(String),
}

impl ScheduleError {
    /// Build an invalid-cron error.
    #[must_use]
    pub fn invalid_cron(expr: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidCron {
            expr: expr.into(),
            reason: reason.into(),
        }
    }
}

impl From<ScheduleError> for PrimeCortexError {
    fn from(e: ScheduleError) -> Self {
        match e {
            ScheduleError::InvalidCron { expr, reason } => {
                PrimeCortexError::InvalidInput(format!("{reason} (expression: {expr})"))
            }
            ScheduleError::UnknownZone { zone } => {
                PrimeCortexError::InvalidInput(format!("unknown time zone: {zone}"))
            }
            ScheduleError::NoNextRun { expr } => {
                PrimeCortexError::InvalidInput(format!("no next run for expression: {expr}"))
            }
            ScheduleError::Job(m) => PrimeCortexError::InvalidInput(m),
        }
    }
}
