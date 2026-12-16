//! Fresh-context review resolution (W6 T45): flag > env >
//! routing-config key > harness.json key > core default
//! (`auto`, 1 round). Extracted from `agent_build.rs` so that
//! file stays thin.

use super::*;

use primecortex_core::ReviewMode;

/// Review mode from a raw value (`--review` flag,
/// `PRIMECORTEX_REVIEW` env, routing-config `review` key, or
/// harness.json `review` key): `off|auto|on`, trimmed,
/// case-insensitive. Anything else is `None` (no opinion — the
/// next layer, else the core default, applies).
pub(crate) fn review_from_value(raw: Option<&str>) -> Option<ReviewMode> {
    ReviewMode::parse(raw)
}

/// Review rounds from a raw value (`--review-rounds`,
/// `PRIMECORTEX_REVIEW_ROUNDS`, routing-config / harness.json
/// `review_rounds`): digits only, clamped to 1..=2 at apply
/// time. Anything else is `None`.
pub(crate) fn review_rounds_from_value(raw: Option<&str>) -> Option<usize> {
    let raw = raw?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}

fn clamped_rounds(rounds: usize) -> usize {
    rounds.clamp(1, primecortex_core::MAX_REVIEW_ROUNDS)
}

/// `review` / `review_rounds` keys from routing-config TOML
/// text (top-level `review = "auto"`, `review_rounds = 1`).
/// Anything else (missing keys, wrong types, unparsable text)
/// is `None` per key.
pub(crate) fn review_from_config_text(text: &str) -> (Option<ReviewMode>, Option<usize>) {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return (None, None);
    };
    let mode = review_from_value(value.get("review").and_then(|v| v.as_str()));
    let rounds = value
        .get("review_rounds")
        .and_then(|v| v.as_integer())
        .and_then(|n| usize::try_from(n).ok());
    (mode, rounds)
}

/// `review` / `review_rounds` keys from `<data_dir>/harness.json`
/// (top-level, or nested under a `review` object as
/// `mode`/`rounds` — mirroring the browser shape key forms).
/// Missing/unparsable file = no opinion.
pub(crate) fn review_from_harness_json_value(
    value: &serde_json::Value,
) -> (Option<ReviewMode>, Option<usize>) {
    let nested = value.get("review").filter(|v| v.is_object());
    let mode_raw = value
        .get("review")
        .and_then(|v| v.as_str())
        .or_else(|| nested.and_then(|n| n.get("mode")).and_then(|v| v.as_str()));
    let rounds_raw = value
        .get("review_rounds")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            nested
                .and_then(|n| n.get("rounds"))
                .and_then(|v| v.as_u64())
        });
    (
        review_from_value(mode_raw),
        rounds_raw.and_then(|n| usize::try_from(n).ok()),
    )
}

/// Review keys from the invocation's `<data_dir>/harness.json`;
/// unreadable/missing = no opinion.
pub(crate) fn review_from_harness_json(data: &Path) -> (Option<ReviewMode>, Option<usize>) {
    let Ok(text) = std::fs::read_to_string(data.join("harness.json")) else {
        return (None, None);
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(value) => review_from_harness_json_value(&value),
        Err(_) => (None, None),
    }
}

/// Review keys from the invocation's routing config file
/// (`--config` / `$PRIMECORTEX_CONFIG`); unreadable/missing =
/// no opinion.
pub(crate) fn review_from_routing(flags: &Flags) -> (Option<ReviewMode>, Option<usize>) {
    let Some(path) = routing_source(flags) else {
        return (None, None);
    };
    match std::fs::read_to_string(path) {
        Ok(text) => review_from_config_text(&text),
        Err(_) => (None, None),
    }
}

/// Pure precedence pick: flag > env > routing > harness >
/// `None` (the config's current value — the core default —
/// stands).
pub(crate) fn review_pick<T: Copy>(
    flag: Option<T>,
    env: Option<T>,
    routing: Option<T>,
    harness: Option<T>,
) -> Option<T> {
    flag.or(env).or(routing).or(harness)
}

/// Apply the full review resolution to `cfg`: `--review` /
/// `--review-rounds` flag > `PRIMECORTEX_REVIEW` /
/// `PRIMECORTEX_REVIEW_ROUNDS` env > routing-config keys >
/// harness.json keys (only when `data` is known) > whatever
/// `cfg` already carries (core default `auto` / 1 round, or an
/// env value `agent_config_for` applied). Idempotent.
pub(crate) fn apply_review_resolution(
    cfg: &mut primecortex_core::AgentConfig,
    flags: &Flags,
    data: Option<&Path>,
) {
    let (routing_mode, routing_rounds) = review_from_routing(flags);
    let (harness_mode, harness_rounds) = match data {
        Some(dir) => review_from_harness_json(dir),
        None => (None, None),
    };
    if let Some(mode) = review_pick(
        review_from_value(flags.agent.review.as_deref()),
        review_from_value(env_nonempty("PRIMECORTEX_REVIEW").as_deref()),
        routing_mode,
        harness_mode,
    ) {
        cfg.review = mode;
    }
    if let Some(rounds) = review_pick(
        flags.agent.review_rounds,
        review_rounds_from_value(env_nonempty("PRIMECORTEX_REVIEW_ROUNDS").as_deref()),
        routing_rounds,
        harness_rounds,
    ) {
        cfg.review_rounds = clamped_rounds(rounds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_value_parsing() {
        assert_eq!(review_from_value(Some("off")), Some(ReviewMode::Off));
        assert_eq!(review_from_value(Some(" AUTO ")), Some(ReviewMode::Auto));
        assert_eq!(review_from_value(Some("ON")), Some(ReviewMode::On));
        assert_eq!(review_from_value(Some("sometimes")), None);
        assert_eq!(review_from_value(None), None);
        assert_eq!(review_rounds_from_value(Some("2")), Some(2));
        assert_eq!(review_rounds_from_value(Some(" 1 ")), Some(1));
        assert_eq!(review_rounds_from_value(Some("-1")), None);
        assert_eq!(review_rounds_from_value(Some("two")), None);
        assert_eq!(clamped_rounds(0), 1);
        assert_eq!(clamped_rounds(9), primecortex_core::MAX_REVIEW_ROUNDS);
    }

    #[test]
    fn review_config_text_keys() {
        let (mode, rounds) = review_from_config_text("review = \"on\"\nreview_rounds = 2\n");
        assert_eq!(mode, Some(ReviewMode::On));
        assert_eq!(rounds, Some(2));
        let (mode, rounds) = review_from_config_text("review = 3\nreview_rounds = \"x\"\n");
        assert_eq!(mode, None);
        assert_eq!(rounds, None);
        let (mode, rounds) = review_from_config_text("not [valid");
        assert_eq!((mode, rounds), (None, None));
    }

    #[test]
    fn review_harness_json_forms() {
        let flat = serde_json::json!({"review": "off", "review_rounds": 2});
        assert_eq!(
            review_from_harness_json_value(&flat),
            (Some(ReviewMode::Off), Some(2))
        );
        let nested = serde_json::json!({"review": {"mode": "on", "rounds": 1}});
        assert_eq!(
            review_from_harness_json_value(&nested),
            (Some(ReviewMode::On), Some(1))
        );
        let empty = serde_json::json!({});
        assert_eq!(review_from_harness_json_value(&empty), (None, None));
    }

    #[test]
    fn review_pick_precedence_flag_env_routing_harness() {
        let pick = review_pick(
            Some(ReviewMode::Off),
            Some(ReviewMode::On),
            Some(ReviewMode::Auto),
            Some(ReviewMode::On),
        );
        assert_eq!(pick, Some(ReviewMode::Off), "flag wins");
        let pick = review_pick(
            None,
            Some(ReviewMode::On),
            Some(ReviewMode::Auto),
            Some(ReviewMode::Off),
        );
        assert_eq!(pick, Some(ReviewMode::On), "env beats routing+harness");
        let pick = review_pick(None, None, None, Some(ReviewMode::Off));
        assert_eq!(pick, Some(ReviewMode::Off), "harness is last opinion");
        let pick: Option<ReviewMode> = review_pick(None, None, None, None);
        assert_eq!(pick, None, "no opinion anywhere keeps the default");
    }
}
