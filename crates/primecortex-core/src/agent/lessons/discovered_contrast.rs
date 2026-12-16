//! Contrast derivation (T51, split out of `discovered_structure`
//! for the file-size cap): the direct-route step count of a
//! fact's action and the `(a)` in-turn-recovery / `(b)` costly-
//! shortcut contrast facts the writer consults.

use super::discovered::DiscoveredFacts;
use super::discovered_structure::ContrastInput;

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
