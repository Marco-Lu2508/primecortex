//! Repeat-mistake holdout report assembly (pure).

use super::holdout::*;
use super::power::{holdout_decision, holdout_power_check};
use std::collections::HashSet;

/// Result of [`holdout_report`] (Opus Runde 6 Q4 primary/secondary
/// metrics, purely read-side).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutReport {
    /// All input sessions (assigned or not).
    pub total_sessions: usize,
    /// Sessions with a persisted arm (`on` or `holdout`).
    pub assigned_sessions: usize,
    /// Metrics for the `on` (treatment) arm.
    pub on: HoldoutArmMetrics,
    /// Metrics for the `holdout` arm.
    pub holdout: HoldoutArmMetrics,
    /// Fraction of assigned sessions with zero eligible lessons
    /// (`None` when there are no assigned sessions). High values
    /// mean the learning layer is mostly inert (Opus Q4: below
    /// 15% eligible, fix retrieval/coverage before lesson quality).
    pub fraction_zero_eligible: Option<f64>,
    /// Opus Runde 7 Q2 power check (additive): sizes the holdout
    /// from the FIRST sessions' zero-eligible fraction and the
    /// observed rates, so an underpowered read at n = 200 is
    /// recognised before anyone acts on it.
    pub power_check: HoldoutPowerCheck,
    /// Convenience mirror of
    /// `holdout_decision(report)` evaluated at build time — the
    /// same pre-registered rule, cached so report consumers do
    /// not each re-derive it. Purely derived; never persisted.
    pub decision_hint: HoldoutDecision,
}

/// Repeat-mistake holdout report over assembled session inputs
/// (Opus Runde 6, Q4). Pure and read-only: dedupes signatures per
/// session, buckets by persisted arm, and returns `None` for any
/// rate whose inputs are missing instead of a fabricated zero.
///
/// Decision context (pre-registered, Opus Q4 — see module docs of
/// `crate::holdout`): at n = 200 if the repeat-rate CI includes
/// zero, a point estimate ≤ 0 (or new-signature rate up > 2
/// points) turns the learning layer off by default; a favorable
/// point estimate continues to the n needed for 80% power; an
/// eligible-session fraction < 15% means coverage/retrieval, not
/// lesson quality, is the problem. H = 50 for the first ~400
/// sessions, then 20.
///
/// Runde 7 hardening (additive): every report now also carries a
/// [`HoldoutPowerCheck`] sized from the first sessions'
/// zero-eligible fraction (so an underpowered n = 200 is named
/// before it is read) and a pre-registered sequential decision
/// from [`holdout_decision`] cached in
/// [`HoldoutReport::decision_hint`]. Rates/counts above are
/// unchanged — this only ADDS fields.
#[must_use]

pub fn holdout_report(sessions: &[HoldoutSessionInput]) -> HoldoutReport {
    use std::collections::HashSet;
    /// Per-arm accumulators (all rates stay local until the end —
    /// no scratch encoding in the public struct).
    #[derive(Default, Clone, Copy)]
    struct Acc {
        sessions: usize,
        eligible_sessions: usize,
        /// Eligible sessions WITH occurrence data / of those, repeated.
        repeat_den: usize,
        repeat_num: usize,
        /// Any eligible session missing occurrence data poisons the
        /// arm's repeat rate to `None`.
        repeat_poisoned: bool,
        /// Sessions WITH occurrence data / of those, with ≥1 new
        /// (non-eligible) occurred signature.
        new_den: usize,
        new_num: usize,
        /// Any session missing occurrence data poisons the new-rate.
        new_poisoned: bool,
    }
    let mut acc = [Acc::default(), Acc::default()];
    let mut assigned = 0usize;
    for session in sessions {
        let Some(arm) = session.arm else {
            continue;
        };
        assigned += 1;
        let slot = match arm {
            HoldoutArm::On => &mut acc[0],
            HoldoutArm::Holdout => &mut acc[1],
        };
        slot.sessions += 1;
        let eligible: HashSet<MistakeSignature> =
            session.eligible_signatures.iter().cloned().collect();
        let is_eligible = !eligible.is_empty();
        if is_eligible {
            slot.eligible_sessions += 1;
        }
        let Some(occurred) = &session.occurred_signatures else {
            slot.new_poisoned = true;
            if is_eligible {
                slot.repeat_poisoned = true;
            }
            continue;
        };
        slot.new_den += 1;
        let has_new = occurred
            .iter()
            .any(|o| !eligible.iter().any(|sig| o.matches_eligible(sig)));
        if has_new {
            slot.new_num += 1;
        }
        if is_eligible {
            slot.repeat_den += 1;
            if eligible
                .iter()
                .any(|sig| occurred.iter().any(|o| o.matches_eligible(sig)))
            {
                slot.repeat_num += 1;
            }
        }
    }
    let finish = |a: Acc| HoldoutArmMetrics {
        sessions: a.sessions,
        eligible_sessions: a.eligible_sessions,
        repeat_rate: if a.repeat_poisoned || a.repeat_den == 0 {
            None
        } else {
            Some(a.repeat_num as f64 / a.repeat_den as f64)
        },
        new_signature_rate: if a.new_poisoned || a.new_den == 0 {
            None
        } else {
            Some(a.new_num as f64 / a.new_den as f64)
        },
    };
    let mut report = HoldoutReport {
        total_sessions: sessions.len(),
        assigned_sessions: assigned,
        on: finish(acc[0]),
        holdout: finish(acc[1]),
        fraction_zero_eligible: None,
        power_check: HoldoutPowerCheck::default(),
        decision_hint: HoldoutDecision::Continue,
    };
    if assigned > 0 {
        let zero = assigned - report.on.eligible_sessions - report.holdout.eligible_sessions;
        report.fraction_zero_eligible = Some(zero as f64 / assigned as f64);
    }
    report.power_check = holdout_power_check(&report);
    report.decision_hint = holdout_decision(&report);
    report
}
