//! The ONE reasoning-effort mapping for every wire (D4).
//!
//! Unknown effort words are an error (`InvalidInput`), never a
//! silent downgrade: a caller asking for `"turbo"` must learn
//! their word was not understood instead of quietly receiving a
//! default. Each wire maps the parsed [`EffortLevel`] to the
//! highest value that wire actually accepts — in particular
//! `max` never reaches a wire that has no `max` (OpenAI/Responses
//! cap at `xhigh`, Gemini thinking levels cap at `high`).

use primecortex_types::{PrimeCortexError, Result};

/// A parsed reasoning-effort level (wire-independent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EffortLevel {
    /// Cheapest reasoning (`minimal`).
    Minimal,
    /// Low reasoning.
    Low,
    /// Medium reasoning (`standard` folds here).
    Medium,
    /// High reasoning.
    High,
    /// Extra-high reasoning (the top of the OpenAI ladder).
    XHigh,
    /// Highest reasoning the caller can ask for; each wire maps
    /// it to its own ceiling.
    Max,
}

/// Parse an effort word. Empty / `none` / `off` mean "no effort
/// requested" (`Ok(None)`); known words parse to their level;
/// anything else is an `InvalidInput` error.
pub fn parse_effort(raw: &str) -> Result<Option<EffortLevel>> {
    let word = raw.trim().to_ascii_lowercase();
    match word.as_str() {
        "" | "none" | "off" => Ok(None),
        "minimal" => Ok(Some(EffortLevel::Minimal)),
        "low" => Ok(Some(EffortLevel::Low)),
        "medium" | "standard" => Ok(Some(EffortLevel::Medium)),
        "high" | "on" => Ok(Some(EffortLevel::High)),
        "xhigh" => Ok(Some(EffortLevel::XHigh)),
        "max" => Ok(Some(EffortLevel::Max)),
        other => Err(PrimeCortexError::InvalidInput(format!(
            "unknown reasoning effort '{other}' (expected minimal, low, medium, high, xhigh, max, or none)"
        ))),
    }
}

/// OpenAI-compatible chat wire (`reasoning_effort` field): the
/// accepted ladder tops out at `xhigh`; `max` maps there, never
/// verbatim.
#[must_use]
pub const fn openai_effort(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::Minimal => "minimal",
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::XHigh | EffortLevel::Max => "xhigh",
    }
}

/// OpenAI Responses wire (`reasoning.effort`): same ladder as the
/// chat wire today.
#[must_use]
pub const fn responses_effort(level: EffortLevel) -> &'static str {
    openai_effort(level)
}

/// Anthropic Messages thinking budget for `level` (the single
/// table shared by the Anthropic, Vertex-Anthropic and
/// Azure-Anthropic wires, D20).
#[must_use]
pub const fn anthropic_budget(level: EffortLevel) -> u32 {
    match level {
        EffortLevel::Minimal => 1024,
        EffortLevel::Low => 2048,
        EffortLevel::Medium => 4096,
        EffortLevel::High => 8192,
        EffortLevel::XHigh => 12288,
        EffortLevel::Max => 16384,
    }
}

/// Anthropic native `output_config.effort` value for adaptive thinking
/// (Claude 5.x and Opus 4.7/4.8+).
#[must_use]
pub const fn anthropic_effort(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::Minimal | EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::XHigh => "xhigh",
        EffortLevel::Max => "max",
    }
}

/// Whether an Anthropic/Vertex/Azure model ID uses adaptive thinking +
/// `output_config.effort` instead of legacy `budget_tokens`.
#[must_use]
pub fn anthropic_uses_adaptive_thinking(model_id: &str) -> bool {
    let m = model_id.trim().to_ascii_lowercase();
    m.contains("claude-opus-4.7")
        || m.contains("claude-opus-4-7")
        || m.contains("claude-opus-4.8")
        || m.contains("claude-opus-4-8")
        || m.contains("claude-opus-5")
        || m.contains("claude-sonnet-5")
        || m.contains("claude-haiku-5")
        || m.contains("claude-fable-5")
}

/// Resolve `(effective_max_tokens, budget_tokens)` for an
/// Anthropic-shaped wire (D1): when the caller gave no
/// `max_tokens`, it is RAISED above the budget; when the caller
/// gave one, the budget is clamped to leave 1024 tokens of
/// headroom. Returns `None` when thinking cannot fit at all
/// (caller max too small) — the caller then omits `thinking`
/// honestly instead of sending a body Anthropic rejects with
/// 400 (`budget_tokens` must be < `max_tokens`).
#[must_use]
pub fn anthropic_thinking(
    level: EffortLevel,
    caller_max_tokens: Option<u32>,
    default_max_tokens: u32,
) -> Option<(u32, u32)> {
    let budget = anthropic_budget(level);
    match caller_max_tokens {
        None => {
            let effective_max = default_max_tokens.max(budget + 1024);
            Some((effective_max, budget))
        }
        Some(max) => {
            let capped = budget.min(max.saturating_sub(1024).max(1024));
            if max > capped {
                Some((max, capped))
            } else {
                None
            }
        }
    }
}

/// Gemini 3/4 `thinkingLevel`: the ladder tops out at `high`.
#[must_use]
pub const fn gemini_thinking_level(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::Minimal => "minimal",
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High | EffortLevel::XHigh | EffortLevel::Max => "high",
    }
}

/// Gemini 2.5 `thinkingBudget` tokens for `level`.
#[must_use]
pub const fn gemini_thinking_budget(level: EffortLevel) -> u32 {
    match level {
        EffortLevel::Minimal | EffortLevel::Low => 2048,
        EffortLevel::Medium => 8192,
        EffortLevel::High => 16384,
        EffortLevel::XHigh | EffortLevel::Max => 24576,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_words_parse_and_aliases_fold() {
        let level = |word: &str| parse_effort(word).expect("known word");
        assert_eq!(level(""), None);
        assert_eq!(level("none"), None);
        assert_eq!(level(" OFF "), None);
        assert_eq!(level("minimal"), Some(EffortLevel::Minimal));
        assert_eq!(level("Low"), Some(EffortLevel::Low));
        assert_eq!(level("standard"), Some(EffortLevel::Medium));
        assert_eq!(level("medium"), Some(EffortLevel::Medium));
        assert_eq!(level("high"), Some(EffortLevel::High));
        assert_eq!(level("xhigh"), Some(EffortLevel::XHigh));
        assert_eq!(level("max"), Some(EffortLevel::Max));
    }

    #[test]
    fn unknown_words_error_never_downgrade() {
        for word in ["turbo", "ultra", "maximum", "veryhigh", "0"] {
            let err = parse_effort(word).expect_err("unknown effort must error");
            assert!(
                matches!(err, PrimeCortexError::InvalidInput(_)),
                "{word}: {err:?}"
            );
        }
    }

    #[test]
    fn max_maps_to_each_wires_ceiling_never_verbatim() {
        assert_eq!(openai_effort(EffortLevel::Max), "xhigh");
        assert_eq!(responses_effort(EffortLevel::Max), "xhigh");
        assert_eq!(gemini_thinking_level(EffortLevel::Max), "high");
        assert_eq!(gemini_thinking_level(EffortLevel::XHigh), "high");
        assert_eq!(openai_effort(EffortLevel::High), "high");
        assert_eq!(responses_effort(EffortLevel::Minimal), "minimal");
    }

    #[test]
    fn anthropic_thinking_raises_max_or_clamps_budget() {
        // No caller max: raised strictly above the budget (D1).
        let (max, budget) = anthropic_thinking(EffortLevel::Max, None, 8192).expect("fits");
        assert_eq!(budget, 16384);
        assert!(max > budget, "max {max} must exceed budget {budget}");
        // Caller max present: budget clamped, max untouched.
        let (max, budget) = anthropic_thinking(EffortLevel::Max, Some(8192), 8192).expect("fits");
        assert_eq!(max, 8192);
        assert!(budget < max);
        // Small caller max with a small budget still fits.
        let (max, budget) = anthropic_thinking(EffortLevel::Low, Some(8192), 8192).expect("fits");
        assert_eq!((max, budget), (8192, 2048));
        // Impossible fit: thinking is omitted (None), never an
        // invalid body with budget >= max.
        assert_eq!(anthropic_thinking(EffortLevel::Max, Some(1024), 8192), None);
        assert_eq!(anthropic_thinking(EffortLevel::High, Some(512), 8192), None);
    }

    #[test]
    fn default_output_cap_keeps_thinking_budget_below_max() {
        // W5 T33: the documented default cap (16384) must keep the
        // Anthropic invariant max_tokens > budget_tokens at EVERY
        // effort level — the budget clamps, the cap never rises.
        for level in [
            EffortLevel::Minimal,
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::XHigh,
            EffortLevel::Max,
        ] {
            let (max, budget) =
                anthropic_thinking(level, Some(16_384), 8192).expect("fits under default cap");
            assert_eq!(max, 16_384, "{level:?}: caller cap untouched");
            assert!(
                budget < max,
                "{level:?}: budget {budget} must be < max {max}"
            );
        }
    }

    #[test]
    fn anthropic_budget_table_is_the_single_ladder() {
        assert_eq!(anthropic_budget(EffortLevel::Minimal), 1024);
        assert_eq!(anthropic_budget(EffortLevel::Medium), 4096);
        assert_eq!(anthropic_budget(EffortLevel::High), 8192);
        assert_eq!(anthropic_budget(EffortLevel::Max), 16384);
    }
}
