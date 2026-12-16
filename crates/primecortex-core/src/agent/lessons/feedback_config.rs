//! T53 config: feedback-reflection gate (`off|auto|on`, default
//! `auto` = reflect on failed verdicts). Mirrors the T45 review
//! mode shape so CLI/config parsing reads uniformly.

/// Whether an external verdict triggers a feedback reflection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeedbackReflectionMode {
    /// Never reflect on external feedback.
    Off,
    /// Reflect on failed verdicts (and explicit
    /// `needs_reflection` requests). Passed verdicts without the
    /// flag stay quiet.
    #[default]
    Auto,
    /// Reflect on every verdict that carries feedback.
    On,
}

impl FeedbackReflectionMode {
    /// Stable lowercase label (`off|auto|on`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }

    /// Parse `off|auto|on` (trimmed, case-insensitive); anything
    /// else is `None` (the caller keeps its default).
    #[must_use]
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value?.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            _ => None,
        }
    }

    /// Trigger rule (T53 item 2 + T54 item 3, explicit flags
    /// only — no keyword guessing): `off` never; `on` whenever
    /// feedback is present; `auto` on a failed or UNKNOWN
    /// verdict (`outcome == None`, with feedback), or when the
    /// caller set `needs_reflection`. Passed verdicts reflect
    /// only via the flag (facts-from-successes rides `on`/`flag`).
    #[must_use]
    pub fn triggers_outcome(
        self,
        outcome: Option<bool>,
        needs_reflection: bool,
        has_feedback: bool,
    ) -> bool {
        match self {
            Self::Off => false,
            Self::On => has_feedback || needs_reflection,
            Self::Auto => outcome != Some(true) || needs_reflection,
        }
    }

    /// Boolean-outcome trigger (pre-T54 callers/tests).
    #[must_use]
    pub fn triggers(self, passed: bool, needs_reflection: bool, has_feedback: bool) -> bool {
        self.triggers_outcome(Some(passed), needs_reflection, has_feedback)
    }
}
