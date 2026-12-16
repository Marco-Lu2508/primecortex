//! Feedback-reflection resolution (W6 T53): flag > env >
//! routing-config key > harness.json key > core default
//! (`auto`). Mirrors `review_cfg.rs`.

use super::*;

use primecortex_core::FeedbackReflectionMode;

/// Mode from a raw value (`--feedback-reflection` flag,
/// `PRIMECORTEX_FEEDBACK_REFLECTION` env, routing-config or
/// harness.json `feedback_reflection` key): `off|auto|on`.
pub(crate) fn feedback_from_value(raw: Option<&str>) -> Option<FeedbackReflectionMode> {
    FeedbackReflectionMode::parse(raw)
}

/// `feedback_reflection` key from routing-config TOML text.
pub(crate) fn feedback_from_config_text(text: &str) -> Option<FeedbackReflectionMode> {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return None;
    };
    feedback_from_value(value.get("feedback_reflection").and_then(|v| v.as_str()))
}

/// `feedback_reflection` key from a harness.json value
/// (top-level or nested `feedback_reflection.mode`).
pub(crate) fn feedback_from_harness_json_value(
    value: &serde_json::Value,
) -> Option<FeedbackReflectionMode> {
    let nested = value.get("feedback_reflection").filter(|v| v.is_object());
    let raw = value
        .get("feedback_reflection")
        .and_then(|v| v.as_str())
        .or_else(|| nested.and_then(|n| n.get("mode")).and_then(|v| v.as_str()));
    feedback_from_value(raw)
}

/// Apply feedback-reflection resolution to `cfg` (idempotent).
pub(crate) fn apply_feedback_resolution(
    cfg: &mut primecortex_core::AgentConfig,
    flags: &Flags,
    data: Option<&Path>,
) {
    let routing = feedback_from_routing(flags);
    let harness = match data {
        Some(dir) => feedback_from_harness_json(dir),
        None => None,
    };
    if let Some(mode) = super::review_cfg::review_pick(
        feedback_from_value(flags.agent.feedback_reflection.as_deref()),
        feedback_from_value(env_nonempty("PRIMECORTEX_FEEDBACK_REFLECTION").as_deref()),
        routing,
        harness,
    ) {
        cfg.feedback_reflection = mode;
    }
}

fn feedback_from_routing(flags: &Flags) -> Option<FeedbackReflectionMode> {
    let path = crate::cli::provider::routing_source(flags)?;
    let text = std::fs::read_to_string(path).ok()?;
    feedback_from_config_text(&text)
}

fn feedback_from_harness_json(data: &Path) -> Option<FeedbackReflectionMode> {
    let text = std::fs::read_to_string(data.join("harness.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    feedback_from_harness_json_value(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_value_parsing() {
        assert_eq!(
            feedback_from_value(Some("off")),
            Some(FeedbackReflectionMode::Off)
        );
        assert_eq!(
            feedback_from_value(Some(" AUTO ")),
            Some(FeedbackReflectionMode::Auto)
        );
        assert_eq!(feedback_from_value(Some("sometimes")), None);
        assert_eq!(feedback_from_value(None), None);
    }

    #[test]
    fn feedback_config_and_harness_keys() {
        assert_eq!(
            feedback_from_config_text("feedback_reflection = \"on\"\n"),
            Some(FeedbackReflectionMode::On)
        );
        let v: serde_json::Value = serde_json::json!({"feedback_reflection": {"mode": "off"}});
        assert_eq!(
            feedback_from_harness_json_value(&v),
            Some(FeedbackReflectionMode::Off)
        );
    }
}
