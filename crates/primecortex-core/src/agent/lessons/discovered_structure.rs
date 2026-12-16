//! Structured lesson assembly (T44): turn-slice evidence
//! extraction, situation/action/why derivation from the T32
//! discovered facts, the contrast gate for auto-detected lessons,
//! and the ledger consult the writers share. Kept separate from
//! `discovered_write` so both discovered and sub-trajectory writes
//! reuse the same structuring pass.

use primecortex_types::Message;

use super::super::*;
use super::discovered::DiscoveredFacts;

/// Caller-supplied contrast facts for one auto lesson (T44 item 3):
/// `(a)` in-turn recovery (a failing attempt followed by a success
/// of the same intent — the T35/T37 detector shape),
/// `(b)` the trajectory contains the shortcut path and the turn
/// was costly (steps above the scope p50),
/// `(c)` recurrence (≥2 sessions, same scope) — computed by the
/// store consult, not the caller.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ContrastInput {
    /// (a) failing attempt → success of the same intent in-turn.
    pub in_turn_recovery: bool,
    /// (b) shortcut path present and turn steps over the p50.
    pub costly_shortcut: bool,
}

/// Evidence span of one turn slice: indices into the turn's
/// resulted tool-call sequence plus the call hashes to cite.
#[derive(Debug, Clone, Default)]
pub(crate) struct SliceEvidence {
    /// First evidence step (resulted-call index in the slice).
    pub first_step: i64,
    /// Last evidence step (inclusive).
    pub last_step: i64,
    /// Tool-call content hashes in turn order.
    pub call_hashes: Vec<String>,
}

/// Resulted tool calls of the turn slice in order (name + args):
/// the step sequence evidence indices count into.
fn slice_calls(history: &[Message]) -> Vec<(String, serde_json::Value)> {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let mut have_result: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolResult { tool_call_id, .. } = part {
                have_result.insert(tool_call_id.as_str());
            }
        }
    }
    let mut out: Vec<(String, serde_json::Value)> = Vec::new();
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
                && have_result.contains(id.as_str())
            {
                out.push((name.clone(), arguments.clone()));
            }
        }
    }
    out
}

/// Evidence span for the steps that carried one pattern: the whole
/// resulted-call sequence of the turn (the lesson's action was
/// proven by the turn's successful tail; failed attempts before it
/// are part of the contrast story).
#[must_use]
pub(crate) fn slice_evidence(history: &[Message]) -> SliceEvidence {
    let calls = slice_calls(history);
    let call_hashes: Vec<String> = calls
        .iter()
        .map(|(name, args)| primecortex_memory::tool_call_hash(name, args))
        .collect();
    let last = call_hashes.len().saturating_sub(1);
    SliceEvidence {
        first_step: 0,
        last_step: i64::try_from(last).unwrap_or(i64::MAX),
        call_hashes,
    }
}

/// Turn-ordinal helper: how many episodes preceded this slice in
/// `history` (user-message count − 1) + 1. Multi-turn sessions get
/// ascending ordinals; a fresh session's first turn is 1.
#[must_use]
pub(crate) fn turn_ordinal(history: &[Message]) -> i64 {
    let user_count = history.iter().filter(|m| m.role == Role::User).count();
    i64::try_from(user_count.max(1)).unwrap_or(i64::MAX)
}

/// Situation phrase for one discovered fact (generalised: no task
/// values — the fact fields are already sanitized shapes).
#[must_use]
pub(crate) fn situation_of(facts: &DiscoveredFacts) -> String {
    match facts.kind {
        super::discovered::DiscoveredKind::FailedRetry => {
            let target = if facts.program.is_empty() {
                facts.tool.as_str()
            } else {
                facts.program.as_str()
            };
            format!("`{target}` fails ({cls})", cls = facts.fail_class)
        }
        super::discovered::DiscoveredKind::VerifyRetry => format!(
            "the verification `{prog}` fails",
            prog = if facts.shape.is_empty() {
                facts.program.as_str()
            } else {
                facts.shape.as_str()
            },
        ),
        super::discovered::DiscoveredKind::Exploration => {
            "exploring this site takes many steps".to_owned()
        }
    }
}

/// Action phrase for one discovered fact (the verbatim action half
/// of the legacy templates, without the "instead of repeating"
/// tail — the why carries the contrast).
#[must_use]
pub(crate) fn action_of(facts: &DiscoveredFacts) -> String {
    match facts.kind {
        super::discovered::DiscoveredKind::FailedRetry => {
            if facts.shape.is_empty() || facts.shape == facts.program {
                let target = if facts.program.is_empty() {
                    facts.tool.as_str()
                } else {
                    facts.program.as_str()
                };
                format!("retry `{target}` with changed arguments")
            } else if facts.program.is_empty() {
                format!(
                    "retry `{tool}` with changed arguments (keys: {shape})",
                    tool = facts.tool,
                    shape = facts.shape,
                )
            } else {
                format!(
                    "retry it with the changed arguments `{shape}`",
                    shape = facts.shape,
                )
            }
        }
        super::discovered::DiscoveredKind::VerifyRetry => format!(
            "fix the cause first and re-run `{prog}` until it passes",
            prog = if facts.shape.is_empty() {
                facts.program.as_str()
            } else {
                facts.shape.as_str()
            },
        ),
        super::discovered::DiscoveredKind::Exploration => {
            if let Some((chain, pattern)) = facts.shape.split_once(" @ ") {
                format!("follow {chain} (path `{pattern}`) directly")
            } else if facts.shape.contains('|') || facts.shape.starts_with("cmd:") {
                let items: Vec<String> = facts
                    .shape
                    .split('|')
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| {
                        let item = s.trim_start_matches("cmd:");
                        (!primecortex_memory::lesson_hygiene::path_item_is_garbled(item))
                            .then(|| format!("`{item}`"))
                    })
                    .collect();
                let joined = items.join(", ");
                if joined.is_empty() {
                    String::new()
                } else {
                    format!("go directly to {joined}")
                }
            } else {
                format!(
                    "follow the short path `{shape}` directly",
                    shape = facts.shape
                )
            }
        }
    }
}

/// Why phrase (one-line evidence summary) for one fact + contrast
/// inputs: names the contrast kind and the step count so a later
/// reader can re-derive the claim from the evidence slice.
#[must_use]
pub(crate) fn why_of(_facts: &DiscoveredFacts, contrast: ContrastInput, steps: usize) -> String {
    let mut kinds: Vec<&str> = Vec::new();
    if contrast.in_turn_recovery {
        kinds.push("recovered in-turn");
    }
    if contrast.costly_shortcut {
        kinds.push("exploration cost over direct route");
    }
    if kinds.is_empty() {
        format!("discovered in {steps} steps")
    } else {
        format!("{}; turn took {steps} steps", kinds.join(", "))
    }
}

/// Build the full structured lesson for one fact: situation,
/// action, why, evidence pointer, and the contrast list (recurrence
/// is added by the writer after its store consult).
#[must_use]
pub(crate) fn structure_for(
    facts: &DiscoveredFacts,
    session_id: &str,
    history: &[Message],
    contrast: ContrastInput,
    steps: usize,
) -> primecortex_memory::LessonStructure {
    let slice = slice_evidence(history);
    let mut structure = primecortex_memory::LessonStructure {
        situation: situation_of(facts),
        action: action_of(facts),
        why: why_of(facts, contrast, steps),
        evidence: Some(primecortex_memory::LessonEvidence {
            session_id: session_id.to_owned(),
            turn: turn_ordinal(history),
            first_step: slice.first_step,
            last_step: slice.last_step,
        }),
        contrast: Vec::new(),
    };
    if contrast.in_turn_recovery {
        structure.add_contrast(primecortex_memory::CONTRAST_IN_TURN_RECOVERY);
    }
    if contrast.costly_shortcut {
        structure.add_contrast(primecortex_memory::CONTRAST_COSTLY_SHORTCUT);
    }
    structure
}

/// Direct-route step count of a fact's action (T51 cause 2):
/// chain hops (arrow segments) for exploration facts, one
/// command step for retry facts — the cost of going straight
/// there, against which the turn's exploration is measured.
#[must_use]
pub(crate) fn direct_route_steps(facts: &DiscoveredFacts) -> usize {
    use super::discovered::DiscoveredKind;
    match facts.kind {
        DiscoveredKind::Exploration => {
            let chain = facts.shape.split(" @ ").next().unwrap_or(&facts.shape);
            let hops = chain
                .split('\u{2192}')
                .filter(|s| !s.trim().is_empty())
                .count();
            let items = facts
                .shape
                .split('|')
                .filter(|s| !s.trim().is_empty())
                .count();
            hops.max(items).max(1)
        }
        DiscoveredKind::FailedRetry | DiscoveredKind::VerifyRetry => 1,
    }
}

/// Contrast facts for one written lesson (T44 item 3a/b):
/// (a) in-turn recovery — a failing attempt followed by a success
/// of the same intent (the detectors already established this for
/// FailedRetry/VerifyRetry facts; for Exploration facts a recovered
/// tool error from the turn signal is the same shape);
/// (b) costly shortcut — the turn itself was costly per
/// `costly_success_reasons` (steps over p50 / recovered error).
#[must_use]
pub(crate) fn contrast_for(
    facts: &DiscoveredFacts,
    signal: &crate::reflect::TurnSignal,
) -> ContrastInput {
    use super::discovered::DiscoveredKind;
    let in_turn_recovery = matches!(
        facts.kind,
        DiscoveredKind::FailedRetry | DiscoveredKind::VerifyRetry
    ) || signal.recovered_tool_error;
    // (b) costly shortcut (T51): the trajectory contains the
    // shortcut path (this fact IS the compressed path) and the
    // turn's own exploration cost exceeds the direct route by
    // >= 3 steps — in-turn evidence that needs no baseline (at
    // instance 1 there is none, and at instance 2 the p50 is the
    // same task's own cost). Direct route = the action's hop
    // count (one fetch/open per hop). The p50 comparison remains
    // as an additional signal when one exists.
    let direct_steps = direct_route_steps(facts);
    let excess = signal.steps.saturating_sub(direct_steps);
    let p50_signal = match signal.task_p50_steps {
        Some(p50) => signal.steps > p50,
        None => false,
    };
    let costly_shortcut = excess >= 3 || p50_signal;
    ContrastInput {
        in_turn_recovery,
        costly_shortcut,
    }
}
