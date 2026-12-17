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

/// Episodes mode from a raw value (`--episodes`, env
/// `PRIMECORTEX_EPISODES`, routing/harness `episodes` key).
pub(crate) fn episodes_from_value(raw: Option<&str>) -> Option<primecortex_core::EpisodesMode> {
    primecortex_core::EpisodesMode::parse(raw)
}

/// `episodes`/`episodes_k`/`episodes_tokens` keys from routing
/// TOML text.
pub(crate) fn episodes_from_config_text(
    text: &str,
) -> (
    Option<primecortex_core::EpisodesMode>,
    Option<usize>,
    Option<usize>,
) {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return (None, None, None);
    };
    let mode = episodes_from_value(value.get("episodes").and_then(|v| v.as_str()));
    let k = value
        .get("episodes_k")
        .and_then(|v| v.as_integer())
        .and_then(|n| usize::try_from(n).ok());
    let tokens = value
        .get("episodes_tokens")
        .and_then(|v| v.as_integer())
        .and_then(|n| usize::try_from(n).ok());
    (mode, k, tokens)
}

/// `episodes*` keys from a harness.json value.
pub(crate) fn episodes_from_harness_json_value(
    value: &serde_json::Value,
) -> (
    Option<primecortex_core::EpisodesMode>,
    Option<usize>,
    Option<usize>,
) {
    let mode = episodes_from_value(value.get("episodes").and_then(|v| v.as_str()));
    let k = value
        .get("episodes_k")
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok());
    let tokens = value
        .get("episodes_tokens")
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok());
    (mode, k, tokens)
}

/// Apply episodes resolution to `cfg` (flag > env > routing >
/// harness > current). Clamps k 1..=10, tokens >= 64.
pub(crate) fn apply_episodes_resolution(
    cfg: &mut primecortex_core::AgentConfig,
    flags: &Flags,
    data: Option<&Path>,
) {
    let (r_mode, r_k, r_tok) = match routing_source(flags) {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => episodes_from_config_text(&text),
            Err(_) => (None, None, None),
        },
        None => (None, None, None),
    };
    let (h_mode, h_k, h_tok) = match data {
        Some(dir) => match std::fs::read_to_string(dir.join("harness.json")) {
            Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(v) => episodes_from_harness_json_value(&v),
                Err(_) => (None, None, None),
            },
            Err(_) => (None, None, None),
        },
        None => (None, None, None),
    };
    if let Some(m) = super::review_cfg::review_pick(
        episodes_from_value(flags.agent.episodes.as_deref()),
        episodes_from_value(env_nonempty("PRIMECORTEX_EPISODES").as_deref()),
        r_mode,
        h_mode,
    ) {
        cfg.episodes = m;
    }
    if let Some(k) = super::review_cfg::review_pick(flags.agent.episodes_k, None, r_k, h_k) {
        cfg.episodes_k = k.clamp(1, 10);
    }
    if let Some(r) = flags.agent.episodes_recent {
        cfg.episodes_recent = r.min(20);
    } else if let Ok(v) = std::env::var("PRIMECORTEX_EPISODES_RECENT")
        && let Ok(n) = v.trim().parse::<usize>()
    {
        cfg.episodes_recent = n.min(20);
    }
    if let Some(t) = super::review_cfg::review_pick(flags.agent.episodes_tokens, None, r_tok, h_tok)
    {
        cfg.episodes_tokens = t.max(64);
    }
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
