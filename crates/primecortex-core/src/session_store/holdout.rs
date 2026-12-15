//! Production-holdout types and the repeat-mistake report (pure).

use super::power::{holdout_decision, holdout_power_check};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HoldoutArm {
    /// Treatment arm: lessons inject normally.
    On,
    /// Holdout arm: shadow retrieval — nothing injects.
    Holdout,
}

impl HoldoutArm {
    /// Stable storage label (`on` / `holdout`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Holdout => "holdout",
        }
    }

    /// Parse a stored label; unknown values return `None` (a foreign
    /// label is unassigned, never silently bucketed into an arm).
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        match stored.trim() {
            "on" => Some(Self::On),
            "holdout" => Some(Self::Holdout),
            _ => None,
        }
    }
}

/// Mistake signature (Opus Runde 6 Q4): the tuple
/// `(class, tool_name, error_fingerprint, family_tag)` a repeat is
/// counted on.
///
/// - `class` is the pc15-eval taxonomy class when the caller can
///   derive one (honest limit: the stored traces carry no taxonomy,
///   so production rows use the pc12 error class from
///   `primecortex_memory::expel::error_class_from_parts` instead —
///   the field name stays `class` precisely because either source
///   may fill it; use [`MistakeSignature::from_taxonomy_class`] or
///   [`MistakeSignature::from_error_parts`] so the choice is visible
///   at the call site).
/// - `error_fingerprint` is normalized with the pc12 rule
///   ([`primecortex_memory::expel::normalize_error_string`]: first
///   line, lowercased, paths → `<path>`, digit runs → `<n>`, capped)
///   — construction normalizes, so raw and pre-normalized inputs
///   produce the same signature.
/// - `family_tag` is the lesson scope (`scope_glob`) a signature was
///   derived from, when the source is a lesson; `None` = unknown.
///   Matching treats `None` as a wildcard (see
///   [`MistakeSignature::matches_eligible`]) because an occurred
///   error has no lesson scope of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MistakeSignature {
    /// Taxonomy class (pc15-eval) when derivable, else pc12 error
    /// class. Empty = unknown (wildcard on match).
    pub class: String,
    /// Tool that produced the error (empty = unknown, wildcard).
    pub tool_name: String,
    /// Normalized error fingerprint (pc12 rule; empty = unknown).
    pub error_fingerprint: String,
    /// Lesson scope the signature came from (`None` = unknown).
    pub family_tag: Option<String>,
}

impl MistakeSignature {
    /// Build from already-resolved parts; the fingerprint is
    /// normalized with the pc12 rule (idempotent on pre-normalized
    /// input), class/tool are trimmed, an empty family becomes
    /// `None`.
    #[must_use]
    pub fn new(
        class: impl Into<String>,
        tool_name: impl Into<String>,
        error_fingerprint: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self {
            class: class.into().trim().to_owned(),
            tool_name: tool_name.into().trim().to_owned(),
            error_fingerprint: primecortex_memory::expel::normalize_error_string(error_fingerprint),
            family_tag: family_tag.filter(|f| !f.trim().is_empty()),
        }
    }

    /// Signature with a pc15-eval taxonomy class in `class`.
    #[must_use]
    pub fn from_taxonomy_class(
        taxonomy_class: impl Into<String>,
        tool_name: impl Into<String>,
        raw_error: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self::new(taxonomy_class, tool_name, raw_error, family_tag)
    }

    /// Signature with the pc12 error class: `error_class` is the
    /// caller-resolved class (pc12 `error_class_from_parts` output
    /// or `classify_error_string`), `raw_error` gets normalized into
    /// the fingerprint.
    #[must_use]
    pub fn from_error_parts(
        error_class: impl Into<String>,
        tool_name: impl Into<String>,
        raw_error: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self::new(error_class, tool_name, raw_error, family_tag)
    }

    /// Whether `self` (an occurred signature) counts as a repeat of
    /// the eligible lesson signature `eligible`: class, tool and
    /// fingerprint must agree wherever BOTH sides are known (empty
    /// on either side is a wildcard — an unknown field can never
    /// veto a match, but also never create one: at least the
    /// fingerprint must be known and equal on both sides), and the
    /// family tags must agree wherever both are known.
    #[must_use]
    pub fn matches_eligible(&self, eligible: &Self) -> bool {
        if self.error_fingerprint.is_empty() || eligible.error_fingerprint.is_empty() {
            return false;
        }
        if self.error_fingerprint != eligible.error_fingerprint {
            return false;
        }
        if !self.class.is_empty() && !eligible.class.is_empty() && self.class != eligible.class {
            return false;
        }
        if !self.tool_name.is_empty()
            && !eligible.tool_name.is_empty()
            && self.tool_name != eligible.tool_name
        {
            return false;
        }
        if let (Some(a), Some(b)) = (&self.family_tag, &eligible.family_tag)
            && a != b
        {
            return false;
        }
        true
    }
}

/// One session's inputs to [`holdout_report`]: its persisted arm,
/// the mistake signatures of the lessons that were injected (on
/// arm) or shadow-retrieved (holdout arm), and the mistake
/// signatures that occurred in the session AFTER first eligibility
/// (the store loader enforces "later turn than first eligible
/// injection"; synthetic callers must honour the same contract or
/// same-turn on-failure triggers read as repeats). `None` occurred
/// = not observable for this session (no turn records) — the
/// report then rates that metric `None` rather than guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldoutSessionInput {
    /// Owning session id.
    pub session_id: String,
    /// Persisted holdout arm (`None` = unassigned; excluded from
    /// every arm rate, counted in `total_sessions` only).
    pub arm: Option<HoldoutArm>,
    /// Signatures matched to injected/shadow lessons in this
    /// session (deduplicated inside the report).
    pub eligible_signatures: Vec<MistakeSignature>,
    /// Signatures occurring after first eligibility, or `None` when
    /// unobservable.
    pub occurred_signatures: Option<Vec<MistakeSignature>>,
}

/// Per-arm holdout metrics. `None` rates are honest absences (no
/// eligible sessions, or occurrence data missing for an eligible
/// session) — never a fabricated 0.0.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutArmMetrics {
    /// Sessions assigned to this arm.
    pub sessions: usize,
    /// Sessions with ≥1 eligible signature.
    pub eligible_sessions: usize,
    /// Fraction of eligible sessions whose eligible signature
    /// occurred again (`None` when no eligible session has
    /// occurrence data, or any eligible session lacks it).
    pub repeat_rate: Option<f64>,
    /// Fraction of sessions with occurrence data containing at
    /// least one occurred signature matching NO eligible signature
    /// (`None` when no session in the arm has occurrence data, or
    /// any such session lacks it). A lesson-induced NEW error shows
    /// up here; it is a harm signal, not a benefit.
    pub new_signature_rate: Option<f64>,
}

/// Pre-registered holdout thresholds (Opus Runde 6 Q4 / Runde 7
/// Q2+Q4). Named constants so the power check in [`holdout_report`]
/// and the sequential rule in [`holdout_decision`] can never drift
/// apart.
pub const HOLDOUT_MIN_ELIGIBLE_FRACTION: f64 = 0.15;
/// New-signature harm threshold: treatment-arm new-signature rate
/// more than 2 points above the holdout arm kills injection
/// (Opus Runde 6 Q4, carried into Runde 7).
pub const HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD: f64 = 0.02;
/// ±5pp equivalence band for the sequential extension rule
/// (Opus Runde 7, Q2).
pub const HOLDOUT_REDUCTION_EPSILON: f64 = 0.05;
/// First sequential look (assigned sessions, both arms).
pub const HOLDOUT_FIRST_LOOK_SESSIONS: usize = 200;
/// Extended total after the first look; stop extending there
/// regardless of the CI (Opus Runde 7, Q2: "continue to n=400 and
/// then stop").
pub const HOLDOUT_EXTENSION_TOTAL_SESSIONS: usize = 400;
/// Minimum assigned sessions before a sub-15% eligible fraction
/// is read as a coverage problem (the R7 Q2 power check is
/// computed from the first 50 sessions; below that the fraction
/// itself is noise).
pub const HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS: usize = 50;
/// Two-sided α for the power arithmetic (z = 1.959964).
pub const HOLDOUT_POWER_ALPHA: f64 = 0.05;
/// Target power for the sample-size arithmetic (z = 0.841621).
pub const HOLDOUT_POWER_TARGET: f64 = 0.80;

/// Power-check verdict (Opus Runde 7, Q2). `CoverageProblem` is a
/// distinct failure mode, not mere underpowering: with < 15%
/// eligible sessions the layer rarely even gets a chance to act,
/// so retrieval/coverage must be fixed before the repeat-rate
/// effect can be read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoldoutPowerVerdict {
    /// Current per-arm sessions meet the n needed for 80% power
    /// at the observed rates.
    Powered,
    /// A required n could be computed but current sessions fall
    /// short of it.
    Underpowered,
    /// Not enough data to size anything (no assigned sessions, a
    /// missing repeat rate, or an observed reduction of exactly
    /// zero — no finite n powers a zero effect). The honest
    /// default, never a fabricated number.
    #[default]
    Inconclusive,
    /// Eligible fraction < 15% at ≥ 50 assigned sessions: the
    /// problem is coverage/retrieval, not lesson quality.
    CoverageProblem,
}

impl HoldoutPowerVerdict {
    /// Stable lowercase name (`"powered"`, `"underpowered"`,
    /// `"inconclusive"`, `"coverage_problem"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Powered => "powered",
            Self::Underpowered => "underpowered",
            Self::Inconclusive => "inconclusive",
            Self::CoverageProblem => "coverage_problem",
        }
    }
}

/// Power check attached to every [`HoldoutReport`] (Opus Runde 7,
/// Q2). Computed from the first sessions' zero-eligible fraction
/// and the observed repeat rates BEFORE anyone reads an effect at
/// n = 200 — the guard against acting on noise.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutPowerCheck {
    /// Fraction of assigned sessions with ≥1 eligible signature
    /// (`None` when there are no assigned sessions). This is the
    /// recruiting rate that converts eligible-n into sessions.
    pub eligible_fraction: Option<f64>,
    /// Fraction of assigned sessions with zero eligible lessons
    /// (mirrors [`HoldoutReport::fraction_zero_eligible`]; a high
    /// value inflates `required_sessions_per_arm`).
    pub zero_eligible_fraction: Option<f64>,
    /// Sessions per arm needed for 80% power at the observed
    /// rates ([`HOLDOUT_POWER_ALPHA`] = 0.05 two-sided; formula in
    /// the `holdout_power_check` docs). `None` when not computable
    /// (missing rate, zero observed reduction, or no eligible
    /// sessions yet).
    pub required_sessions_per_arm: Option<usize>,
    /// Current sessions in the smaller arm (the bottleneck).
    pub current_sessions_per_arm: usize,
    /// Eligible sessions per arm, `(on, holdout)`.
    pub current_eligible_per_arm: (usize, usize),
    /// Observed primary effect estimate: holdout-arm repeat rate
    /// minus treatment-arm repeat rate (positive = treatment
    /// repeats less = favourable). `None` when either arm's rate
    /// is honestly absent.
    pub repeat_rate_reduction: Option<f64>,
    /// Wald 95% CI on `repeat_rate_reduction` (unpooled SE over
    /// the eligible denominators; degenerate 0/1 rates smoothed
    /// by +0.5/(n+1) for the SE only — see the helper docs).
    pub repeat_rate_reduction_ci95: Option<(f64, f64)>,
    /// Treatment-minus-holdout new-signature rate (positive =
    /// treatment introduces more NEW mistakes = harm signal).
    pub new_signature_increase: Option<f64>,
    /// Overall verdict.
    pub verdict: HoldoutPowerVerdict,
}

/// Pre-registered sequential decision for the production holdout
/// (Opus Runde 7, Q2+Q4; see [`holdout_decision`] for the exact
/// rule order). `Kill` is the R7 "injection off by default"
/// recommendation — [`HoldoutDecision::DISABLED_RECOMMENDED`] is
/// its alias so call sites can say what they mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoldoutDecision {
    /// Keep collecting; no pre-registered trigger fired (also the
    /// honest answer for an empty report — the power verdict then
    /// carries the `inconclusive`).
    #[default]
    Continue,
    /// First look reached, 95% CI on the reduction spans both
    /// −5pp and +5pp: extend to 400 assigned sessions, then stop
    /// extending regardless.
    ExtendTo400,
    /// Stop: injection off by default (writes and shadow logging
    /// stay on). Fired by a new-signature increase > 2pp (harm),
    /// or by a non-positive point estimate once the extension
    /// stage is exhausted/resolved.
    Kill,
    /// Reduction positive and the holdout is powered at 80%:
    /// keep injection on in the treatment arm.
    Keep,
    /// Eligible fraction < 15% (≥ 50 assigned): fix coverage /
    /// retrieval before reading any effect.
    CoverageProblem,
}

impl HoldoutDecision {
    /// R7 Q3/Q4 wording for [`HoldoutDecision::Kill`]: injection
    /// off by default (writes + shadow remain on everywhere).
    pub const DISABLED_RECOMMENDED: Self = Self::Kill;

    /// Stable lowercase name (`"continue"`, `"extend_to_400"`,
    /// `"kill"`, `"keep"`, `"coverage_problem"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::ExtendTo400 => "extend_to_400",
            Self::Kill => "kill",
            Self::Keep => "keep",
            Self::CoverageProblem => "coverage_problem",
        }
    }
}
