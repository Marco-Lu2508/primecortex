//! Offline lesson specificity gate & quality audit (Opus Round 7 Priority #3).
//!
//! Evaluates mined or distilled lessons on concrete mechanism specificity
//! (file paths, syntax/config tokens, error codes, verification commands) and
//! against optional replay failure cases so inert boilerplate cannot dilute the
//! learned-context budget.

use primecortex_memory::lessons::{Lesson, SpecificityVerdict, check_lesson_specificity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-lesson audit result from [`evaluate_lesson_specificity_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonAuditRow {
    /// Lesson id.
    pub id: String,
    /// Scope glob.
    pub scope_glob: String,
    /// Underlying specificity verdict.
    pub verdict: SpecificityVerdict,
}

/// Summary report across a batch of lessons (headline pass-rate metric).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecificityGateSummary {
    /// Total lessons inspected.
    pub total: usize,
    /// Lessons passing the specificity gate.
    pub passed: usize,
    /// Lessons rejected by the specificity gate.
    pub rejected: usize,
    /// Pass rate in `[0.0, 1.0]` (`0.0` when `total == 0`).
    pub pass_rate: f64,
    /// Rejection counts grouped by reason.
    pub rejection_reasons: BTreeMap<String, usize>,
    /// Per-lesson verdicts.
    pub rows: Vec<LessonAuditRow>,
}

/// Evaluate a slice of [`Lesson`]s against the specificity gate and produce
/// a summary report with headline pass rate.
#[must_use]
pub fn evaluate_lesson_specificity_batch(lessons: &[Lesson]) -> SpecificityGateSummary {
    let mut passed = 0usize;
    let mut rejected = 0usize;
    let mut rejection_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut rows = Vec::with_capacity(lessons.len());

    for lesson in lessons {
        let verdict = check_lesson_specificity(
            &lesson.text,
            &lesson.scope_glob,
            lesson.error_signature.as_deref(),
        );
        if verdict.passed {
            passed += 1;
        } else {
            rejected += 1;
            *rejection_reasons.entry(verdict.reason.clone()).or_insert(0) += 1;
        }
        rows.push(LessonAuditRow {
            id: lesson.id.clone(),
            scope_glob: lesson.scope_glob.clone(),
            verdict,
        });
    }
    let total = lessons.len();
    let pass_rate = if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    };
    SpecificityGateSummary {
        total,
        passed,
        rejected,
        pass_rate,
        rejection_reasons,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_memory::lessons::LessonProvenance;

    #[test]
    fn batch_specificity_gate_computes_pass_rate_and_reasons() {
        let prov = LessonProvenance::verified("t1", "s1", 1_700_000_000);
        let good = Lesson::new(
            "When adding a benchmark file, append its stem to `manifest.txt` at repo root.",
            prov.clone(),
        );
        let bad = Lesson::new(
            "[heuristic reflection] review the transcript and repeat what worked.",
            prov,
        );
        let summary = evaluate_lesson_specificity_batch(&[good, bad]);
        assert_eq!(summary.total, 2);
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.rejected, 1);
        assert!((summary.pass_rate - 0.5).abs() < 1e-9);
        assert!(!summary.rejection_reasons.is_empty());
    }
}
