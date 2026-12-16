//! Per-call output-cap resolution (W5 T33): flag > env >
//! routing-config key > core default, extracted from
//! `agent_build.rs` so that file stays thin.

use super::*;

/// Per-call output cap from a raw value (`PRIMECORTEX_MAX_OUTPUT_TOKENS`
/// or the routing-config `max_output_tokens` key): outer `None` =
/// no opinion (unset/empty/invalid — defaults apply); `Some(None)`
/// = provider default (`0`, `none`, `off`); `Some(Some(n))` = cap.
pub(crate) fn max_output_tokens_from_value(raw: Option<&str>) -> Option<Option<u32>> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.to_ascii_lowercase().as_str() {
        "none" | "off" => Some(None),
        _ => raw
            .parse::<u32>()
            .ok()
            .map(|n| if n == 0 { None } else { Some(n) }),
    }
}

/// `max_output_tokens` config key from routing-config TOML text:
/// top-level integer (`0` = provider default). Anything else
/// (missing key, non-integer, unparsable text) is `None`.
pub(crate) fn max_output_tokens_from_config_text(text: &str) -> Option<Option<u32>> {
    let value: toml::Value = toml::from_str(text).ok()?;
    let n = value.get("max_output_tokens")?.as_integer()?;
    u32::try_from(n)
        .ok()
        .map(|n| if n == 0 { None } else { Some(n) })
}

/// Effective per-call output cap (W5 T33): `--max-output-tokens`
/// flag > `PRIMECORTEX_MAX_OUTPUT_TOKENS` env > routing-config
/// `max_output_tokens` > core default
/// ([`primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS`]). Flag `0`
/// selects the provider default explicitly.
pub(crate) fn resolve_max_output_tokens(
    flag: Option<u32>,
    env: Option<Option<u32>>,
    config: Option<Option<u32>>,
) -> Option<u32> {
    if let Some(n) = flag {
        return if n == 0 { None } else { Some(n) };
    }
    if let Some(v) = env {
        return v;
    }
    if let Some(v) = config {
        return v;
    }
    Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)
}

/// [`resolve_max_output_tokens`] for one invocation's flags + env +
/// routing config (same file/env reads as the learning key).
pub(crate) fn max_output_tokens_for_flags(flags: &Flags) -> Option<u32> {
    let env =
        max_output_tokens_from_value(env_nonempty("PRIMECORTEX_MAX_OUTPUT_TOKENS").as_deref());
    let config = routing_source(flags)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| max_output_tokens_from_config_text(&text));
    resolve_max_output_tokens(flags.agent.max_output_tokens, env, config)
}

/// Env-layer cap for helper paths without `Flags`
/// (`PRIMECORTEX_MAX_OUTPUT_TOKENS`): `0`/`none`/`off` = provider
/// default; unset/invalid = core default.
pub(crate) fn env_or_default() -> Option<u32> {
    max_output_tokens_from_value(env_nonempty("PRIMECORTEX_MAX_OUTPUT_TOKENS").as_deref())
        .unwrap_or(Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS))
}
