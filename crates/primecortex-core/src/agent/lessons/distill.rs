//! Episode-grounded pair distillation (Wave 4 learning v2, items 2+3):
//! distill ONE injectable lesson from a success/failure episode pair
//! with a real Reviewer provider — never the deterministic template
//! fallback, which maintains counters/pruning only.
//!
//! Grounding gate (item 2): the distilled rule must pass
//! [`primecortex_memory::lessons::check_lesson_specificity`] AND at
//! least one grounded token from its verdict must appear in an
//! episode digest (the `render_episode_digest` output shape from
//! `reflect.rs`, or the pooled summary text of the other side).
//! Mechanism-shaped tokens the episodes never contained are rejected
//! — quoting the episode is what separates a distilled mechanism
//! from plausible generic advice.

use std::sync::Arc;

use primecortex_provider::Provider;
use primecortex_types::Message;

use crate::reflect::DistilledMechanism;

/// Whether at least one grounded token of `rule` appears in any of
/// `digests` (case-insensitive substring — digests render tool
/// arguments/results verbatim, so an exact mechanism token quoted by
/// the rule is found literally). Returns `false` when the rule fails
/// specificity outright.
#[must_use]
pub(in crate::agent) fn rule_grounded_in_digests(
    rule: &str,
    scope_hint: Option<&str>,
    error_hint: Option<&str>,
    digests: &[&str],
) -> bool {
    let verdict = primecortex_memory::lessons::check_lesson_specificity(
        rule,
        scope_hint.unwrap_or(""),
        error_hint,
    );
    if !verdict.passed {
        return false;
    }
    if !primecortex_memory::lessons_quality::validate_lesson_text(rule).passed {
        return false;
    }
    let lowered: Vec<String> = digests.iter().map(|d| d.to_ascii_lowercase()).collect();
    verdict.grounded_tokens.iter().any(|tok| {
        let needle = tok.to_ascii_lowercase();
        !needle.is_empty() && lowered.iter().any(|d| d.contains(&needle))
    })
}

/// Distill one mechanism lesson from a success/failure pair: ONE
/// Reviewer call (no retry loop), reusing the
/// `reflect.rs::distill_mechanism_lesson` prompt/schema shape,
/// gated by specificity + episode-token grounding against both
/// digests. Provider absence is the caller's concern (this fn takes
/// a concrete provider); provider/parse failure returns `None` and
/// the caller silently keeps the previous behaviour.
pub(in crate::agent) async fn distill_pair_lesson(
    success_digest: &str,
    failure_digest: &str,
    provider: &Arc<dyn Provider>,
) -> Option<DistilledMechanism> {
    if success_digest.trim().is_empty() && failure_digest.trim().is_empty() {
        return None;
    }
    let schema = serde_json::json!({
        "type": "json_schema",
        "json_schema": {
            "name": "distilled_mechanism_lesson",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "rule": { "type": "string" },
                    "trigger": { "type": "string", "enum": ["first_touch", "on_failure", "task_start"] },
                    "scope_hint": { "type": ["string", "null"] },
                    "error_hint": { "type": ["string", "null"] }
                },
                "required": ["rule", "trigger", "scope_hint", "error_hint"],
                "additionalProperties": false
            }
        }
    });
    let req = primecortex_provider::CompletionRequest {
        system: "You compare a successful and a failed attempt at the same task and extract \
                 ONE concrete, reusable repository/tool convention as an imperative rule. \
                 Quote exact file names, config keys, syntax/attributes or CLI flags that \
                 appear in the episodes (e.g. 'name the new file migrations/0003_<name>.sql'). \
                 NEVER output generic advice like 'read files carefully' or 'run tests'. \
                 If no concrete convention was uncovered, set `rule` to an empty string."
            .to_owned(),
        messages: vec![Message::user(format!(
            "Successful episode:\n{success_digest}\n\nFailed episode:\n{failure_digest}"
        ))],
        tools: Vec::new(),
        reasoning_effort: String::new(),
        max_tokens: Some(400),
        response_format: Some(schema),
    };
    let mut raw = String::new();
    let mut stream = provider.stream(req).await.ok()?;
    use futures::StreamExt as _;
    while let Some(event) = stream.next().await {
        match event {
            Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => raw.push_str(&t),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    let mechanism = parse_pair_mechanism(&raw)?;
    if rule_grounded_in_digests(
        &mechanism.rule,
        mechanism.scope_hint.as_deref(),
        mechanism.error_hint.as_deref(),
        &[success_digest, failure_digest],
    ) {
        Some(mechanism)
    } else {
        None
    }
}

/// Parse the strict-schema reply (same fence tolerance as
/// `reflect.rs::parse_distilled_mechanism`): empty rule → `None`;
/// specificity is re-checked by the grounding gate, not here.
fn parse_pair_mechanism(raw: &str) -> Option<DistilledMechanism> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let json_slice = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    let parsed: serde_json::Value = serde_json::from_str(json_slice).ok()?;
    let rule = parsed.get("rule")?.as_str()?.trim();
    if rule.is_empty() {
        return None;
    }
    let trigger = parsed
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("first_touch")
        .trim()
        .to_owned();
    let scope_hint = parsed
        .get("scope_hint")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let error_hint = parsed
        .get("error_hint")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(DistilledMechanism {
        rule: rule.chars().take(500).collect(),
        trigger,
        scope_hint,
        error_hint,
    })
}

#[cfg(test)]
#[path = "distill_tests.rs"]
mod tests;
