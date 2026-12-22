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

/// `thinking` for adaptive models. Claude 4.7 and later leave the text
/// of their thinking blocks empty unless a summary is asked for.
#[must_use]
pub fn anthropic_adaptive_thinking() -> serde_json::Value {
    serde_json::json!({ "type": "adaptive", "display": "summarized" })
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

/// Whether an OpenAI/Azure model id accepts the native `"max"`
/// effort on the Responses wire. Vendor docs (OpenAI reasoning
/// guide; Azure Foundry reasoning guide, Dec 2026): `max` is
/// listed only for the GPT-5.6/6 generation on Responses;
/// everywhere else the ladder stops at `xhigh`. GPT-5.6 is the first
/// documented `max` family; GPT-6 ids qualify by the same
/// generation rule, and callers clamp any other family to
/// `xhigh` with a visible UI note (never silently).
#[must_use]
pub fn model_accepts_responses_max(model_id: &str) -> bool {
    let m = model_id.trim().to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(&m);
    bare.starts_with("gpt-5.6")
        || bare.starts_with("gpt-5.7")
        || bare.starts_with("gpt-5.8")
        || bare.starts_with("gpt-5.9")
        || bare.starts_with("gpt-6")
}

/// Responses-wire effort for `model_id`: native `"max"` only
/// where [`model_accepts_responses_max`] holds, else the
/// `xhigh` ceiling. Chat-completions wires never use this
/// helper — their ladder tops out at `xhigh` ([`openai_effort`]).
#[must_use]
pub fn responses_effort_for(model_id: &str, level: EffortLevel) -> &'static str {
    if level == EffortLevel::Max && model_accepts_responses_max(model_id) {
        return "max";
    }
    responses_effort(level)
}

/// Whether a Gemini model accepts `thinkingLevel: "xhigh"`.
/// Vendor docs (Gemini thinking guide, Dec 2026): `XHIGH` is
/// documented only for Gemini 4 Neon, Gemini 4 Hydrogen and
/// Gemini Helium; every other Gemini model's ladder stops at
/// `high`. `max` has no Gemini thinking level at all.
#[must_use]
pub fn gemini_accepts_xhigh(model_id: &str) -> bool {
    let m = model_id.trim().to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(&m);
    bare.contains("gemini-4-neon")
        || bare.contains("gemini-4-hydrogen")
        || bare.contains("gemini-helium")
        || bare == "4-neon"
}

/// Gemini 3/4 `thinkingLevel` for `model_id`: `xhigh` and `max` become
/// the model's highest level, `xhigh` where [`gemini_accepts_xhigh`]
/// holds and `high` elsewhere (the UI shows the mapping).
#[must_use]
pub fn gemini_thinking_level_for(model_id: &str, level: EffortLevel) -> &'static str {
    if matches!(level, EffortLevel::XHigh | EffortLevel::Max) && gemini_accepts_xhigh(model_id) {
        return "xhigh";
    }
    gemini_thinking_level(level)
}

/// The word a requested level is actually sent as, for the UI's mapping
/// note (`max → xhigh`). `wire` is a `WireKind` name; Vertex and Azure
/// serve several APIs, so there the model decides, exactly as it does for
/// the request itself.
#[must_use]
pub fn mapped_wire_value(wire: &str, model_id: &str, level: EffortLevel) -> &'static str {
    use crate::azure_foundry::AzureFoundryWire;
    use crate::vertex::VertexWire;
    match wire.trim().to_ascii_lowercase().as_str() {
        "responses" => responses_effort_for(model_id, level),
        "messages" => anthropic_effort(level),
        "gemini" => gemini_thinking_level_for(model_id, level),
        "vertex" => match VertexWire::infer_for_model(model_id) {
            VertexWire::Gemini => gemini_thinking_level_for(model_id, level),
            VertexWire::AnthropicClaude => anthropic_effort(level),
            VertexWire::MetaMuseResponses if level == EffortLevel::Max => "max",
            VertexWire::MetaMuseResponses => responses_effort(level),
            VertexWire::OpenAiPartner | VertexWire::MistralRawPredict => openai_effort(level),
        },
        "azure_foundry" => match AzureFoundryWire::infer_for_model(model_id) {
            AzureFoundryWire::Responses => responses_effort_for(model_id, level),
            AzureFoundryWire::AnthropicMessages => anthropic_effort(level),
            AzureFoundryWire::ChatCompletions | AzureFoundryWire::ModelInference => {
                openai_effort(level)
            }
        },
        _ => openai_effort(level),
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
    fn responses_max_only_for_documented_generations() {
        // OpenAI reasoning guide: Responses accepts `max`
        // (Chat rejects it); the documented families are
        // GPT-5.6 and the GPT-6 generation.
        assert!(model_accepts_responses_max("gpt-5.6-sol"));
        assert!(model_accepts_responses_max("gpt-6.2-sol"));
        assert!(model_accepts_responses_max("gpt-6.3-astra"));
        assert!(!model_accepts_responses_max("gpt-5.5"));
        assert!(!model_accepts_responses_max("gpt-5.2"));
        assert!(!model_accepts_responses_max("o4-mini"));
        assert_eq!(responses_effort_for("gpt-6.2-sol", EffortLevel::Max), "max");
        assert_eq!(responses_effort_for("gpt-5.5", EffortLevel::Max), "xhigh");
        assert_eq!(
            responses_effort_for("gpt-6.2-sol", EffortLevel::XHigh),
            "xhigh"
        );
        // Chat ladder never carries `max` (OpenAI Chat guide:
        // HTTP 400 unsupported_value for gpt-6.3-astra).
        assert_eq!(openai_effort(EffortLevel::Max), "xhigh");
    }

    #[test]
    fn gemini_xhigh_only_for_documented_models() {
        // Gemini thinking guide: XHIGH only on 4-Neon,
        // 4-Hydrogen and Helium; everything else caps at high.
        assert_eq!(
            gemini_thinking_level_for("gemini-4-neon", EffortLevel::XHigh),
            "xhigh"
        );
        assert_eq!(
            gemini_thinking_level_for("gemini-helium", EffortLevel::Max),
            "xhigh"
        );
        assert_eq!(
            gemini_thinking_level_for("gemini-3.5-flash", EffortLevel::XHigh),
            "high"
        );
        assert_eq!(
            gemini_thinking_level_for("gemini-3.5-flash", EffortLevel::Max),
            "high"
        );
        assert!(gemini_accepts_xhigh("gemini-4-hydrogen"));
        assert!(!gemini_accepts_xhigh("gemini-4-carbon"));
    }

    #[test]
    fn mapped_wire_value_names_the_actual_wire_word() {
        assert_eq!(
            mapped_wire_value("chat_completions", "gpt-6.3-astra", EffortLevel::Max),
            "xhigh"
        );
        assert_eq!(
            mapped_wire_value("responses", "gpt-6.3-astra", EffortLevel::Max),
            "max"
        );
        assert_eq!(
            mapped_wire_value("gemini", "gemini-3.5-flash", EffortLevel::Max),
            "high"
        );
        assert_eq!(
            mapped_wire_value("messages", "claude-opus-4-8", EffortLevel::Max),
            "max"
        );
        assert_eq!(
            mapped_wire_value("vertex", "meta/muse-ember-1.1", EffortLevel::Max),
            "max"
        );
        assert_eq!(
            mapped_wire_value("vertex", "gemini-4-neon", EffortLevel::XHigh),
            "xhigh"
        );
        // The model picks the API behind Vertex and Azure.
        for (wire, model, sent) in [
            ("vertex", "claude-opus-5-6@default", "max"),
            ("vertex", "xai/grok-4.7", "xhigh"),
            ("vertex", "gemini-3.8-flash", "high"),
            ("azure_foundry", "gpt-6.2-sol", "max"),
            ("azure_foundry", "gpt-5.5", "xhigh"),
            ("azure_foundry", "claude-opus-5-6", "max"),
        ] {
            assert_eq!(
                mapped_wire_value(wire, model, EffortLevel::Max),
                sent,
                "{wire} {model}"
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
