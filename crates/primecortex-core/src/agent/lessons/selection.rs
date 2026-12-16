//! T46 posterior-utility selection for lesson injection:
//! rank by posterior expected utility, penalise redundancy,
//! stop early on negative posterior, allow at most one
//! probation exploration slot, and boost lessons addressing a
//! failing tool in failure/retry contexts.

use primecortex_memory::{Lesson, LessonUtility};

/// Jaccard token overlap of two lesson texts (lowercased word
/// sets, length ≥ 3). Redundancy penalty input.
#[must_use]
pub fn token_overlap(a: &str, b: &str) -> f64 {
    fn set(text: &str) -> std::collections::HashSet<String> {
        text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '/' && c != '-')
            .filter(|w| w.len() >= 3)
            .map(|w| w.to_ascii_lowercase())
            .collect()
    }
    let sa = set(a);
    let sb = set(b);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = (sa.len() + sb.len()) as f64 - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Selection score: posterior utility × scope precision, minus
/// redundancy penalty against already-selected lessons, plus a
/// failure-context boost when the lesson's tokens name the
/// failing tool (or its action tokens include the tool name).
#[must_use]
pub fn lesson_utility_score(
    lesson: &Lesson,
    util: &LessonUtility,
    selected_texts: &[String],
    failing_tool: Option<&str>,
) -> f64 {
    let posterior = util.posterior_utility(
        lesson.provenance.agent_reported,
        lesson.provenance.verified_outcome,
    );
    let precision = scope_precision_for_rank(util);
    let mut score = posterior * (0.5 + 0.5 * precision);
    for text in selected_texts {
        score -= 1.0 * token_overlap(&lesson.text, text);
    }
    if let Some(tool) = failing_tool {
        let lower = lesson.text.to_ascii_lowercase();
        if lower.contains(&tool.to_ascii_lowercase()) {
            score += 2.0;
        }
    }
    score
}

/// Select up to `max_lessons` lessons from `candidates` (already
/// scope/trigger filtered, store-ranked) for one injection
/// event. Rules (T46 §6):
/// - sort by [`lesson_utility_score`] descending (stable);
/// - early stop: skip lessons with posterior < 0 at n ≥ 3
///   (they are never selected when slots remain, and never
///   fill leftover slots);
/// - probation lessons get at most 1 exploration slot;
/// - redundancy: a candidate whose token overlap with any
///   already-selected lesson is ≥ 0.8 is skipped.
#[must_use]
pub fn select_lessons_by_utility(
    candidates: &[(Lesson, LessonUtility)],
    utilities_of: &dyn Fn(&str) -> LessonUtility,
    max_lessons: usize,
    failing_tool: Option<&str>,
) -> Vec<Lesson> {
    let _ = utilities_of;
    let mut scored: Vec<(f64, &Lesson, &LessonUtility)> = Vec::with_capacity(candidates.len());
    for (lesson, util) in candidates {
        // T44 candidates (no contrast evidence) are never selected.
        if !lesson.is_injectable() {
            continue;
        }
        let score = lesson_utility_score(lesson, util, &[], failing_tool);
        scored.push((score, lesson, util));
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    let mut out: Vec<Lesson> = Vec::new();
    let mut probation_slots = 0usize;
    for (_score, lesson, util) in scored {
        if out.len() >= max_lessons {
            break;
        }
        // Early stop on negative posterior with evidence.
        if util.n >= 3
            && util.posterior_utility(
                lesson.provenance.agent_reported,
                lesson.provenance.verified_outcome,
            ) < 0.0
        {
            continue;
        }
        if lesson.probation && probation_slots >= 1 {
            continue;
        }
        let redundant = out
            .iter()
            .any(|sel: &Lesson| token_overlap(&lesson.text, &sel.text) >= 0.8);
        if redundant {
            continue;
        }
        if lesson.probation {
            probation_slots += 1;
        }
        out.push((*lesson).clone());
    }
    out
}

/// Precision used for ranking: followed/rendered, with a neutral
/// 0.5 prior weight at rendered = 0 (exploration-friendly).
#[must_use]
pub fn scope_precision_for_rank(util: &LessonUtility) -> f64 {
    if util.rendered <= 0 {
        0.5
    } else {
        util.scope_precision()
    }
}

/// T46 scope-event selection with force bypass and demotion
/// exclusion. `primary` is the triggering path (exclude tokens).
#[must_use]
pub fn apply_scope_selection(
    admitted: Vec<crate::agent::lessons::inject::EligibleLesson>,
    guard: &primecortex_memory::MemoryStore,
    primary: &str,
    max_lessons: usize,
    frozen: bool,
) -> Vec<crate::agent::lessons::inject::EligibleLesson> {
    use crate::agent::lessons::inject::{EligibleLesson, lesson_exclude_tokens};
    if frozen {
        return admitted;
    }
    let mut pairs: Vec<(Lesson, LessonUtility)> = Vec::new();
    let mut forced: Vec<EligibleLesson> = Vec::new();
    let mut excludes: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for e in admitted {
        if e.lesson.force {
            forced.push(e);
        } else if guard.lesson_utility_demoted(&e.lesson).unwrap_or(false) {
            // T44 ledger is live: demoted lessons land there.
            let _ = guard.ledger_reject_lesson(
                &e.lesson,
                primecortex_memory::REJECT_DEMOTED,
                "utility-demoted (T46)",
            );
        } else {
            excludes.insert(e.lesson.id.clone(), e.exclude.clone());
            let util = guard.lesson_utility(&e.lesson.id).unwrap_or_default();
            pairs.push((e.lesson, util));
        }
    }
    let remaining = max_lessons.saturating_sub(forced.len());
    let selected =
        select_lessons_by_utility(&pairs, &|_| LessonUtility::default(), remaining, None);
    let mut rebuilt: Vec<EligibleLesson> = forced;
    for lesson in selected {
        let exclude = excludes
            .get(&lesson.id)
            .cloned()
            .unwrap_or_else(|| lesson_exclude_tokens(primary, &lesson.scope_glob));
        rebuilt.push(EligibleLesson { lesson, exclude });
    }
    rebuilt
}

/// T46 on-failure selection with failing-tool boost.
#[must_use]
pub fn apply_error_selection(
    admitted: Vec<crate::agent::lessons::inject::EligibleLesson>,
    guard: &primecortex_memory::MemoryStore,
    cap: usize,
    raw_error: &str,
    frozen: bool,
) -> Vec<crate::agent::lessons::inject::EligibleLesson> {
    use crate::agent::lessons::inject::EligibleLesson;
    if frozen {
        return admitted;
    }
    let failing_tool = raw_error
        .split_whitespace()
        .find(|w| w.contains('.'))
        .map(|w| {
            w.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | ':'))
                .to_owned()
        });
    let mut pairs: Vec<(Lesson, LessonUtility)> = Vec::new();
    let mut forced: Vec<EligibleLesson> = Vec::new();
    let mut excludes: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for e in admitted {
        if e.lesson.force {
            forced.push(e);
        } else if guard.lesson_utility_demoted(&e.lesson).unwrap_or(false) {
            // T44 ledger is live: demoted lessons land there.
            let _ = guard.ledger_reject_lesson(
                &e.lesson,
                primecortex_memory::REJECT_DEMOTED,
                "utility-demoted (T46)",
            );
        } else {
            excludes.insert(e.lesson.id.clone(), e.exclude.clone());
            let util = guard.lesson_utility(&e.lesson.id).unwrap_or_default();
            pairs.push((e.lesson, util));
        }
    }
    let remaining = cap.saturating_sub(forced.len());
    let selected = select_lessons_by_utility(
        &pairs,
        &|_| LessonUtility::default(),
        remaining,
        failing_tool.as_deref(),
    );
    let mut rebuilt: Vec<EligibleLesson> = forced;
    for lesson in selected {
        let exclude = excludes.get(&lesson.id).cloned().unwrap_or_default();
        rebuilt.push(EligibleLesson { lesson, exclude });
    }
    rebuilt
}
