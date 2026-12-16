//! T46 lesson-utility keyspace: posterior statistics per lesson
//! in a separate table (`lesson_utility`), so the `Lesson` struct
//! (owned by the write path, T44) stays untouched.
//!
//! One row per lesson id: `rendered`, `followed`, `helpful`,
//! `harmful`, `ignored`, `utility_sum` (baseline − steps when
//! followed and passed), `n` (verdicted outcomes), plus the
//! session baselines needed for the scope baseline: verdicted
//! sessions with their steps and whether each lesson rendered.
//! Promotion/demotion read this keyspace: probation → active
//! after ≥2 helpful; demote after ≥2 harmful or posterior
//! utility < 0 at n ≥ 3 (demoted lessons are excluded from
//! retrieval by the core selector and offered to T44's ledger).

use serde::{Deserialize, Serialize};

/// Utility table name.
pub(crate) const T_LESSON_UTILITY: &str = "lesson_utility";
/// Session-verdict table name (idempotency + baselines).
pub(crate) const T_SESSION_VERDICTS: &str = "session_verdicts";

/// Posterior prior by provenance (expected utility in steps):
/// agent-written lessons start higher than auto-templated ones.
fn prior_mean(agent_reported: bool, verified: bool) -> f64 {
    if agent_reported {
        1.0
    } else if verified {
        0.5
    } else {
        0.0
    }
}

/// One lesson's utility statistics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LessonUtility {
    /// Lesson id.
    pub lesson_id: String,
    /// Times rendered (verdicted sessions where it was injected).
    pub rendered: i64,
    /// Times followed (action tokens matched later calls).
    pub followed: i64,
    /// Times helpful (followed, passed, steps ≤ baseline).
    pub helpful: i64,
    /// Times harmful (followed and (failed or steps > 1.5×baseline)).
    pub harmful: i64,
    /// Distinct session ids that produced a Harmful outcome
    /// (T52: demotion needs ≥2 DISTINCT sessions; in-turn records
    /// without a session id are tracked by timestamp bucket).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harmful_sessions: Vec<String>,
    /// Times ignored (rendered, not followed).
    pub ignored: i64,
    /// Sum of (baseline − steps) over followed+passed outcomes.
    pub utility_sum: f64,
    /// Number of verdicted outcomes (`rendered` for verdicted rows).
    pub n: i64,
}

impl LessonUtility {
    /// Ignore rate = ignored / rendered (0 when never rendered).
    #[must_use]
    pub fn ignore_rate(&self) -> f64 {
        if self.rendered <= 0 {
            0.0
        } else {
            self.ignored as f64 / self.rendered as f64
        }
    }

    /// Posterior expected utility (steps saved): Beta/normal-style
    /// shrinkage of the mean utility toward the provenance prior
    /// with prior strength 2 pseudo-observations.
    #[must_use]
    pub fn posterior_utility(&self, agent_reported: bool, verified: bool) -> f64 {
        let prior = prior_mean(agent_reported, verified);
        let denom = (self.n.max(0) as f64) + 2.0;
        (self.utility_sum + 2.0 * prior) / denom
    }

    /// Scope precision: fraction of followed outcomes among
    /// rendered (how often rendering led to its action).
    #[must_use]
    pub fn scope_precision(&self) -> f64 {
        if self.rendered <= 0 {
            0.0
        } else {
            self.followed as f64 / self.rendered as f64
        }
    }
}

/// Deserialize `passed` tolerating legacy plain `bool` rows,
/// `null`, and a missing field (pre-T54 JSON).
fn de_passed_legacy<'de, D>(d: D) -> std::result::Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Legacy {
        Bool(bool),
        Opt(Option<bool>),
    }
    Ok(match Option::<Legacy>::deserialize(d)? {
        Some(Legacy::Bool(b)) => Some(b),
        Some(Legacy::Opt(o)) => o,
        None => None,
    })
}

/// One external session verdict (idempotency + baseline store).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionVerdictRow {
    /// Session id the verdict belongs to.
    pub session_id: String,
    /// Caller-reported outcome (`None` = unknown, T54: free-text
    /// feedback without a structured grade). Serde-default `None`
    /// — pre-T54 rows stored a plain `bool`; the custom default
    /// keeps old JSON (`true`/`false`) readable via `passed_legacy`.
    #[serde(default, deserialize_with = "de_passed_legacy")]
    pub passed: Option<bool>,
    /// Steps consumed (`None` = unknown, efficiency-neutral).
    pub steps: Option<i64>,
    /// Lesson ids rendered in this session (included rows).
    pub rendered_lesson_ids: Vec<String>,
    /// External feedback text (T53, capped at write; `None` when
    /// the caller reported no feedback). Serde-default `None`
    /// keeps pre-T53 rows readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Reviewer-judged outcome (`OUTCOME:` line, T54 reporting
    /// only — never feeds utility counters, it is unverified).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged_outcome: Option<bool>,
    /// Unix seconds the verdict was recorded.
    pub recorded_at: i64,
}

/// Outcome classification for one rendered lesson in one verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LessonOutcomeClass {
    /// followed ∧ passed ∧ steps ≤ baseline.
    Helpful,
    /// followed ∧ (failed ∨ steps > 1.5 × baseline).
    Harmful,
    /// not followed.
    Ignored,
    /// anything else (e.g. followed+passed but no baseline).
    Neutral,
}

/// Classify one outcome per T46 §4 formulas (T52: the SINGLE
/// harm source — every other counter path was removed).
///
/// `passed` distinguishes a REAL failure (`Some(false)` — the
/// session was verdicted failed, or an explicit checker
/// failure) from an UNVERIFIED outcome (`None` — no evidence
/// either way: in-turn turns without verification, external
/// verdicts never recorded). Unverified is never harmful and
/// never helpful from efficiency alone: followed+unverified
/// is Neutral (or Helpful when a real baseline exists and
/// steps ≤ baseline — the pass is then established by the
/// baseline comparison, T51 semantics).
#[must_use]
pub fn classify_outcome(
    followed: bool,
    passed: Option<bool>,
    steps: Option<i64>,
    baseline: Option<f64>,
) -> LessonOutcomeClass {
    if !followed {
        return LessonOutcomeClass::Ignored;
    }
    match (passed, steps, baseline) {
        // Followed + REALLY failed is harmful on its own.
        (Some(false), _, _) => LessonOutcomeClass::Harmful,
        // Followed + passed/verdicted efficiency arms need a
        // MEANINGFUL baseline (>=2 without-lesson sessions —
        // the caller's contract; no fallback).
        (_, Some(s), Some(b)) if b > 0.0 && passed != Some(false) => {
            if passed == Some(true) && (s as f64) > 1.5 * b {
                LessonOutcomeClass::Harmful
            } else if (s as f64) <= b {
                LessonOutcomeClass::Helpful
            } else {
                LessonOutcomeClass::Neutral
            }
        }
        _ => LessonOutcomeClass::Neutral,
    }
}

/// Median of a non-empty step sample (upper median).
#[must_use]
pub fn median_steps(samples: &[i64]) -> Option<f64> {
    let mut v: Vec<i64> = samples.iter().copied().filter(|&n| n > 0).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2] as f64)
}
