//! Whole-store lesson views and structure-scoped retrieval
//! (T32, second `impl MemoryStore` block): all-scope counts,
//! fingerprint/subject queries, and the new-row anti-junk check
//! (normalized-text dedupe + per-scope cap) used by
//! `upsert_lesson`.

use crate::lessons::{Lesson, load_all_lessons};
use crate::store::MemoryStore;
use primecortex_types::{PrimeCortexError, Result};

/// Hard cap on lessons per scope glob (T32 anti-junk): an insert that
/// would exceed it is refused with `InvalidInput` naming the scope.
/// Replaces by id never grow the count and stay allowed.
pub const MAX_LESSONS_PER_SCOPE: usize = 50;

/// Anti-junk gate for a NEW lesson row (empty id): an identical
/// normalized text already stored under the same scope resolves
/// to the existing id (`Ok(Some(id))`); a scope already holding
/// [`MAX_LESSONS_PER_SCOPE`] lessons refuses (`Err`); otherwise
/// the caller proceeds with a fresh insert (`Ok(None)`). The
/// scan runs before the write transaction; concurrent handles
/// can race the count by the in-flight write, which the cap
/// tolerates (a junk bound, not a security invariant).
pub(crate) fn new_lesson_antijunk(
    store: &MemoryStore,
    text: &str,
    scope_glob: &str,
) -> Result<Option<String>> {
    // LEARN-13: same-scope candidates via the scope_exact index
    // (prefix superset; equality re-checked below); whole-store
    // fallback when the index is unavailable.
    let candidates = crate::lessons_index::fetch_scope_exact_candidates(store, scope_glob)?;
    let all = match candidates {
        Some(c) => c,
        None => load_all_lessons(store)?,
    };
    let normalized_new = crate::rank::normalize_text(text);
    if let Some(dup) = all.iter().find(|l| {
        l.scope_glob == scope_glob && crate::rank::normalize_text(&l.text) == normalized_new
    }) {
        return Ok(Some(dup.id.clone()));
    }
    // T52 near-duplicates merge BEFORE the cap check (a merged
    // proposal never grows the scope).
    if let Some(dup) = crate::lesson_merge::find_action_duplicate_in(&all, text, scope_glob) {
        return Ok(Some(dup));
    }
    let in_scope = all.iter().filter(|l| l.scope_glob == scope_glob).count();
    if in_scope >= MAX_LESSONS_PER_SCOPE {
        return Err(PrimeCortexError::InvalidInput(format!(
            "lesson refused: scope {scope_glob:?} already holds \
             {MAX_LESSONS_PER_SCOPE} lessons (per-scope cap)"
        )));
    }
    Ok(None)
}

impl crate::lessons::LessonProvenance {
    /// Provenance for a lesson the model saved mid-turn via
    /// `memory.add` (T32): `verified_outcome` and `sub_trajectory`
    /// stay `false` — no episode evidence backs it — and the store
    /// admits the row through the `agent_reported` flag (see
    /// [`MemoryStore::upsert_lesson`]).
    #[must_use]
    pub fn agent_reported(
        trace_ref: impl Into<String>,
        source_session: impl Into<String>,
        created_at: i64,
    ) -> Self {
        Self {
            trace_ref: trace_ref.into(),
            source_session: source_session.into(),
            created_at,
            verified_outcome: false,
            sub_trajectory: false,
            agent_reported: true,
        }
    }
}

impl MemoryStore {
    /// Every stored lesson (id order), after the freshness check.
    /// The honest whole-store view behind counters and audits —
    /// unlike [`Self::lessons_for_scope`], no scope filter applies.
    pub fn all_lessons(&self) -> Result<Vec<Lesson>> {
        load_all_lessons(self)
    }

    /// Number of stored lessons in **all** scopes (T32 honest
    /// counter). `0` on an empty store.
    pub fn count_lessons(&self) -> Result<usize> {
        Ok(load_all_lessons(self)?.len())
    }

    /// Candidate lessons (T44 contrast gate): auto-detected rows
    /// stored without contrast evidence (`injectable == false`).
    /// Never injected; listed by `memory lessons --candidates`.
    pub fn candidate_lessons(&self) -> Result<Vec<Lesson>> {
        Ok(load_all_lessons(self)?
            .into_iter()
            .filter(|l| !l.injectable && !l.force)
            .collect())
    }

    /// Structure-scoped retrieval (T32): lessons whose `scope_glob`
    /// is a structure fingerprint (`fpws:`/`fpweb:`) or a subject
    /// scope (`subj:…`, see [`crate::subject`]) matching `probe`,
    /// ranked like [`Self::lessons_for_scope`] with one precision
    /// tier: lessons whose embedded fingerprint component equals
    /// an `fpws:` probe rank before subject-only matches.
    /// Non-structure lessons never match here (global-scope
    /// lessons included) — this query is the turn-start structure
    /// probe, kept separate so ordinary path queries keep their
    /// existing semantics. `force` lessons match any probe (pc24
    /// exemption); quarantined lessons are excluded (force
    /// exempt); probation lessons are included and flagged for
    /// the caller to gate.
    pub fn lessons_for_fingerprint(&self, probe: &str) -> Result<Vec<Lesson>> {
        fn fp_tier(lesson: &Lesson, probe: &str) -> u8 {
            if lesson.scope_glob == probe {
                return 0;
            }
            if let Some((_, Some(fp))) = crate::subject::parse_subject_scope(&lesson.scope_glob)
                && fp == probe
            {
                return 0;
            }
            1
        }
        let now = chrono::Utc::now().timestamp();
        // LEARN-13: struct+force bucket candidates only;
        // whole-store fallback when unavailable.
        let candidates = crate::lessons_index::fetch_fingerprint_candidates(self)?;
        let pool = match candidates {
            Some(c) => c,
            None => load_all_lessons(self)?,
        };
        let mut matched: Vec<Lesson> = pool
            .into_iter()
            .filter(|l| l.force || (!l.quarantined && !l.is_demoted() && l.is_injectable()))
            .filter(|l| {
                l.force
                    || (crate::subject::is_structure_scope(&l.scope_glob)
                        && crate::subject::structure_scope_matches(&l.scope_glob, probe))
            })
            .collect();
        matched.sort_by(|a, b| {
            fp_tier(a, probe)
                .cmp(&fp_tier(b, probe))
                .then_with(|| {
                    crate::lessons_quality::lesson_rank_tier(a)
                        .cmp(&crate::lessons_quality::lesson_rank_tier(b))
                })
                .then_with(|| {
                    b.rank_score(now)
                        .partial_cmp(&a.rank_score(now))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.injections.cmp(&a.injections))
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                .then_with(|| a.id.cmp(&a.id))
        });
        Ok(matched)
    }
}
