//! Holdout power check and sequential decision rule (pure).

use super::holdout::{
    HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS, HOLDOUT_EXTENSION_TOTAL_SESSIONS,
    HOLDOUT_FIRST_LOOK_SESSIONS, HOLDOUT_MIN_ELIGIBLE_FRACTION,
    HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD, HOLDOUT_POWER_ALPHA, HOLDOUT_POWER_TARGET,
    HOLDOUT_REDUCTION_EPSILON, HoldoutDecision, HoldoutPowerCheck, HoldoutPowerVerdict,
};
use super::report::HoldoutReport;

fn holdout_power_z(alpha_or_power: f64) -> f64 {
    if alpha_or_power <= HOLDOUT_POWER_ALPHA {
        1.959_964
    } else {
        0.841_621
    }
}

/// Wald SE of a difference of two proportions. Returns `None`
/// when either eligible denominator is 0 (the report then says
/// what it honestly can: no CI). A degenerate 0/1 rate makes the
/// naive SE collapse, so each rate is smoothed to
/// `(k + 0.5) / (n + 1)` FOR THE SE ONLY — the point estimates
/// and the reported rates stay unsmoothed.
fn holdout_rate_se(k1: usize, n1: usize, k2: usize, n2: usize) -> Option<f64> {
    if n1 == 0 || n2 == 0 {
        return None;
    }
    let smoothed = |k: usize, n: usize| (k as f64 + 0.5) / (n as f64 + 1.0);
    let (p1, p2) = (smoothed(k1, n1), smoothed(k2, n2));
    Some(((p1 * (1.0 - p1) / n1 as f64) + (p2 * (1.0 - p2) / n2 as f64)).sqrt())
}

/// Opus Runde 7, Q2 power check over a finished report. Pure and
/// read-only; called by [`holdout_report`] and usable standalone
/// on a hand-built report (the sequential-rule tests do exactly
/// that, which is why the denominators are re-derived from the
/// report's own eligible counts + rates instead of scratch state).
///
/// **Formula** (normal approximation, two-sided α =
/// [`HOLDOUT_POWER_ALPHA`], target power
/// [`HOLDOUT_POWER_TARGET`]): with observed eligible-arm repeat
/// rates p_t (treatment/`on`) and p_c (control/`holdout`) and the
/// pooled mean p̄ = (p_t + p_c) / 2, the eligible sessions needed
/// per arm are
///
/// `n_elig = (z_{1−α/2}·√(2·p̄·(1−p̄)) + z_{power}·√(p_t·(1−p_t) + p_c·(1−p_c)))² / (p_c − p_t)²`
///
/// mirroring the R7 worked example (30% → 15% needs ≈ 120 eligible
/// per arm). Sessions per arm are then
/// `ceil(n_elig / eligible_fraction)`, where `eligible_fraction`
/// is estimated from the assigned sessions seen so far — this is
/// exactly the R7 instruction to run the power check "from the
/// first 50 sessions' zero-eligible fraction" (`n = 200` with
/// 30% eligible gives only ~30 eligible per arm and is therefore
/// underpowered for that effect). Rates are smoothed
/// `(k+0.5)/(n+1)` inside the formula (see `holdout_rate_se`) so
/// a degenerate 0/1 arm cannot collapse the required n to 0.
///
/// Denominator note (honest limit): the report exposes eligible
/// session counts and rates but not the occurred-data denominators
/// the rates were computed over; the power check therefore uses
/// each arm's eligible-session count as the denominator. That is
/// exact whenever occurrence data is complete (the normal case:
/// an eligible session without occurrence data already poisons
/// its arm's rate to `None`, and with it this whole check).
///
/// Verdicts, in order:
///
/// 1. [`HoldoutPowerVerdict::CoverageProblem`] — eligible
///    fraction < 15% at ≥ 50 assigned sessions.
/// 2. [`HoldoutPowerVerdict::Inconclusive`] — no assigned
///    sessions, a missing repeat rate, a zero eligible fraction,
///    or an observed reduction of exactly 0 (no finite n powers
///    a null effect; a NEGATIVE reduction is sized by magnitude
///    so the report still names the n a real effect would need).
/// 3. [`HoldoutPowerVerdict::Powered`] — a required n exists and
///    the smaller arm already meets it.
/// 4. [`HoldoutPowerVerdict::Underpowered`] — otherwise.
///
/// Honest limits: the eligible fraction and the rates are point
/// estimates from the same (early, small) data; the verdict says
/// "at the observed rates", never "the true effect needs n".
#[must_use]
pub fn holdout_power_check(report: &HoldoutReport) -> HoldoutPowerCheck {
    let assigned = report.assigned_sessions;
    let eligible_total = report.on.eligible_sessions + report.holdout.eligible_sessions;
    let eligible_fraction = if assigned > 0 {
        Some(eligible_total as f64 / assigned as f64)
    } else {
        None
    };
    let current_per_arm = report.on.sessions.min(report.holdout.sessions);

    let reduction = match (report.holdout.repeat_rate, report.on.repeat_rate) {
        (Some(c), Some(t)) => Some(c - t),
        _ => None,
    };
    // Numerators re-derived from rate × eligible denominator
    // (rates from `holdout_report` are exact k/n over these
    // denominators when present).
    let den1 = report.on.eligible_sessions;
    let den2 = report.holdout.eligible_sessions;
    let k1 = report
        .on
        .repeat_rate
        .map_or(0, |r| (r * den1 as f64).round() as usize);
    let k2 = report
        .holdout
        .repeat_rate
        .map_or(0, |r| (r * den2 as f64).round() as usize);
    let ci95 = match (reduction, holdout_rate_se(k1, den1, k2, den2)) {
        (Some(d), Some(se)) => {
            let half = holdout_power_z(HOLDOUT_POWER_ALPHA) * se;
            Some((d - half, d + half))
        }
        _ => None,
    };
    let new_increase = match (
        report.on.new_signature_rate,
        report.holdout.new_signature_rate,
    ) {
        (Some(t), Some(c)) => Some(t - c),
        _ => None,
    };

    // Required sessions per arm at the observed rates.
    let required = (|| {
        let (Some(p_t), Some(p_c)) = (report.on.repeat_rate, report.holdout.repeat_rate) else {
            return None;
        };
        let frac = eligible_fraction?;
        if frac <= 0.0 || p_t == p_c || den1 == 0 || den2 == 0 {
            return None;
        }
        let smooth = |k: usize, n: usize| (k as f64 + 0.5) / (n as f64 + 1.0);
        let (pt, pc) = (smooth(k1, den1), smooth(k2, den2));
        let p_bar = (pt + pc) / 2.0;
        let z_a = holdout_power_z(HOLDOUT_POWER_ALPHA);
        let z_b = holdout_power_z(HOLDOUT_POWER_TARGET);
        let numer = z_a * (2.0 * p_bar * (1.0 - p_bar)).sqrt()
            + z_b * (pt * (1.0 - pt) + pc * (1.0 - pc)).sqrt();
        let n_elig = (numer / (pc - pt)).powi(2);
        Some((n_elig / frac).ceil() as usize)
    })();

    let verdict = if assigned >= HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS
        && eligible_fraction.is_some_and(|f| f < HOLDOUT_MIN_ELIGIBLE_FRACTION)
    {
        HoldoutPowerVerdict::CoverageProblem
    } else {
        match required {
            Some(req) if current_per_arm >= req => HoldoutPowerVerdict::Powered,
            Some(_) => HoldoutPowerVerdict::Underpowered,
            None => HoldoutPowerVerdict::Inconclusive,
        }
    };

    HoldoutPowerCheck {
        eligible_fraction,
        zero_eligible_fraction: report.fraction_zero_eligible,
        required_sessions_per_arm: required,
        current_sessions_per_arm: current_per_arm,
        current_eligible_per_arm: (
            report.on.eligible_sessions,
            report.holdout.eligible_sessions,
        ),
        repeat_rate_reduction: reduction,
        repeat_rate_reduction_ci95: ci95,
        new_signature_increase: new_increase,
        verdict,
    }
}

/// Pre-registered sequential decision rule for the production
/// holdout (Opus Runde 7, Q2 + Q4). Pure and read-only; it reads
/// only the report's `power_check` and arm counts, so synthetic
/// reports exercise the exact rule that live data will meet.
///
/// # The rule, verbatim in substance (R7 Q2/Q4)
///
/// 1. **Harm first.** New-signature rate up > 2pp in the treatment
///    arm → [`HoldoutDecision::Kill`] (injection off by default;
///    writes and shadow logging stay on). A suspected harm signal
///    outranks every coverage/effect read.
/// 2. **Coverage.** Eligible fraction < 15% at ≥ 50 assigned
///    sessions → [`HoldoutDecision::CoverageProblem`] (fix
///    retrieval/coverage before lesson quality).
/// 3. **First look.** At n ≥ 200 assigned, if the 95% CI on the
///    repeat-rate reduction spans BOTH −5pp and +5pp →
///    [`HoldoutDecision::ExtendTo400`] — and only before the
///    extension: at n ≥ 400 the extension is exhausted and this
///    takes the final branch below instead of extending forever.
/// 4. **Final / powered branch** (only at n ≥ 200 and powered):
///    point estimate ≤ 0 → [`HoldoutDecision::Kill`]; point
///    estimate > 0 → [`HoldoutDecision::Keep`].
/// 5. Otherwise [`HoldoutDecision::Continue`].
///
/// Between the first look and the extension this rule is
/// deliberately conservative in the OTHER direction too: an
/// underpowered report at n ≥ 200 whose CI does not span the full
/// ±5pp band also continues (it has not earned a verdict), while
/// a powered, positive, non-spanning report keeps injection on.
/// An empty report yields `Continue` with an `inconclusive`
/// power verdict — never a fabricated decision.
#[must_use]
pub fn holdout_decision(report: &HoldoutReport) -> HoldoutDecision {
    let pc = &report.power_check;
    // 1) Harm outranks everything (R7 Q4 kill criterion in the
    //    R6 harm form: new-signature increase > 2pp).
    if let Some(inc) = pc.new_signature_increase
        && inc > HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD
    {
        return HoldoutDecision::Kill;
    }
    // 2) Coverage problem (R7 Q2: < 15% eligible).
    if pc.verdict == HoldoutPowerVerdict::CoverageProblem {
        return HoldoutDecision::CoverageProblem;
    }
    let n = report.assigned_sessions;
    if n < HOLDOUT_FIRST_LOOK_SESSIONS {
        return HoldoutDecision::Continue;
    }
    let Some((ci_lo, ci_hi)) = pc.repeat_rate_reduction_ci95 else {
        // No honest CI (missing rate/data): cannot extend, cannot
        // kill — keep collecting; the power verdict says why.
        return HoldoutDecision::Continue;
    };
    let spans_band = ci_lo < -HOLDOUT_REDUCTION_EPSILON && ci_hi > HOLDOUT_REDUCTION_EPSILON;
    // 3) Sequential extension, exactly once.
    if spans_band && n < HOLDOUT_EXTENSION_TOTAL_SESSIONS {
        return HoldoutDecision::ExtendTo400;
    }
    // 4) Final branch — only once powered, or once the extension
    //    stage is exhausted (n ≥ 400): the R7 "then stop
    //    regardless" read.
    let resolved =
        pc.verdict == HoldoutPowerVerdict::Powered || n >= HOLDOUT_EXTENSION_TOTAL_SESSIONS;
    if !resolved {
        return HoldoutDecision::Continue;
    }
    match pc.repeat_rate_reduction {
        Some(d) if d <= 0.0 => HoldoutDecision::Kill,
        Some(_) => HoldoutDecision::Keep,
        None => HoldoutDecision::Continue,
    }
}
