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

/// Fill unset token-budget fields with the documented CLI/ACP
/// defaults (A10/D1, T40-A): turn 2M / session 10M provider-reported
/// tokens (see `primecortex_core::DEFAULT_MAX_TURN_TOKENS`). Explicit
/// caller caps are preserved; only `None` fields are filled, so a
/// CLI-built agent never runs uncapped (mirrors the T33 output-cap
/// resolution in `flags_agent_config`).
pub(crate) fn with_default_budgets(cfg: &mut AgentConfig) {
    if cfg.budget.max_turn_tokens.is_none() {
        cfg.budget.max_turn_tokens = Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS);
    }
    if cfg.budget.max_session_tokens.is_none() {
        cfg.budget.max_session_tokens = Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS);
    }
}

#[cfg(test)]
mod budget_default_tests {
    use crate::cli::{Flags, agent_config, flags_agent_config};
    use primecortex_core::AgentConfig;

    use super::with_default_budgets;

    #[test]
    fn cli_builders_set_default_budgets_and_output_cap() {
        // A10/D1 (T40-A): CLI-built agents carry the documented budget
        // defaults (2M turn / 10M session) and the T33 output cap —
        // never uncapped. Pure-field assertions on the builders.
        let cfg = flags_agent_config(&Flags::default());
        assert_eq!(
            cfg.budget.max_turn_tokens,
            Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS)
        );
        assert_eq!(
            cfg.budget.max_session_tokens,
            Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS)
        );
        assert_eq!(
            cfg.max_output_tokens,
            Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)
        );
        // The helper path (web/daemon/tui factories via `agent_config`)
        // carries the same budget defaults.
        let helper = agent_config(None);
        assert_eq!(
            helper.budget.max_turn_tokens,
            Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS)
        );
        // Explicit caller caps survive the fill (only unset fields fill).
        let mut explicit = AgentConfig::default();
        explicit.budget.max_turn_tokens = Some(123);
        with_default_budgets(&mut explicit);
        assert_eq!(explicit.budget.max_turn_tokens, Some(123));
        assert_eq!(
            explicit.budget.max_session_tokens,
            Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS)
        );
    }
}
