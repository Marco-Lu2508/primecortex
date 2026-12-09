//! Deterministic memory-ranking eval: fixed fixtures, fixed `now`, exact
//! rank expectations. No provider, no clock, no network — the same store
//! contents always produce the same ordering, which is what makes this a
//! gate instead of a flaky smoke test.

use primecortex_memory::{MemoryStore, RecallQuery};
use primecortex_types::{MemoryEntry, MemoryKind};

/// Fixed reference time for every fixture (2023-11-14T22:13:20Z).
pub const FIXTURE_NOW: i64 = 1_700_000_000;
const DAY: i64 = 24 * 3600;

/// One ranking expectation: after seeding [`fixture_entries`], this query
/// must return entries whose texts are exactly `expected_first` (in order).
#[derive(Debug, Clone)]
pub struct RankExpectation {
    /// Scenario name (stable, used in reports).
    pub name: String,
    /// Recall query text.
    pub query: String,
    /// Tag filter (any-of).
    pub tags: Vec<String>,
    /// Expected texts in rank order (prefix of the result list).
    pub expected_first: Vec<String>,
}

fn entry(
    kind: MemoryKind,
    text: &str,
    conf: f32,
    used_offset_days: i64,
    tags: &[&str],
) -> MemoryEntry {
    let mut e = MemoryEntry::new(kind, text);
    e.confidence = conf;
    e.created_at = FIXTURE_NOW - 200 * DAY;
    e.last_used_at = FIXTURE_NOW - used_offset_days * DAY;
    e.tags = tags.iter().map(|t| (*t).to_owned()).collect();
    e
}

/// The deterministic fixture corpus. Filler documents give FTS5 bm25 a sane
/// IDF so text relevance differentiates between candidates.
#[must_use]
pub fn fixture_entries() -> Vec<MemoryEntry> {
    let mut out = Vec::new();
    for i in 0..20 {
        out.push(entry(
            MemoryKind::Fact,
            &format!("filler doc {i} gardening cooking travel music"),
            0.5,
            0,
            &[],
        ));
    }
    out.push(entry(
        MemoryKind::Fact,
        "database migration rollback plan",
        0.9,
        0,
        &["project:example"],
    ));
    out.push(entry(MemoryKind::Fact, "database", 0.9, 0, &[]));
    out.push(entry(
        MemoryKind::Fact,
        "database migration rollback notes",
        0.1,
        180,
        &["project:example"],
    ));
    out.push(entry(
        MemoryKind::Lesson,
        "always run cargo clippy before committing",
        0.85,
        2,
        &["ci"],
    ));
    out.push(entry(
        MemoryKind::Lesson,
        "run clippy tests",
        0.85,
        0,
        &["ci"],
    ));
    out.push(entry(
        MemoryKind::Preference,
        "prefers concise answers without preamble",
        0.95,
        1,
        &["style"],
    ));
    out
}

/// The ranking scenarios every memory change must keep satisfying.
#[must_use]
pub fn rank_expectations() -> Vec<RankExpectation> {
    vec![
        RankExpectation {
            name: "rank-relevant-fresh-first".into(),
            query: "database migration rollback".into(),
            tags: Vec::new(),
            expected_first: vec![
                "database migration rollback plan".into(),
                "database".into(),
                "database migration rollback notes".into(),
            ],
        },
        RankExpectation {
            name: "rank-tag-filter".into(),
            query: "database migration".into(),
            tags: vec!["project:example".into()],
            expected_first: vec![
                "database migration rollback plan".into(),
                "database migration rollback notes".into(),
            ],
        },
        RankExpectation {
            name: "rank-lesson-by-recency".into(),
            query: "run clippy".into(),
            tags: vec!["ci".into()],
            expected_first: vec![
                // Both lessons match "run"+"clippy"; the fresher, equally
                // confident one must win under default weights.
                "run clippy tests".into(),
                "always run cargo clippy before committing".into(),
            ],
        },
    ]
}

/// Outcome of running one ranking expectation.
#[derive(Debug, Clone, PartialEq)]
pub struct RankOutcome {
    /// Scenario name.
    pub name: String,
    /// 1.0 when the result prefix matches exactly, else the fraction of
    /// expected positions that matched (0.0–1.0).
    pub score: f32,
    /// Actual ranked texts (prefix, same length as expected).
    pub actual_first: Vec<String>,
    /// Expected texts.
    pub expected_first: Vec<String>,
}

impl RankOutcome {
    /// Whether this scenario passed exactly.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.score >= 0.999
    }
}

/// Run every expectation against a freshly seeded in-memory store.
#[must_use]
pub fn run_rank_eval() -> Vec<RankOutcome> {
    run_rank_eval_on(&fixture_entries(), &rank_expectations())
}

/// Run expectations against `entries` (seeded into a fresh in-memory store).
/// Deterministic: fixed `now`, default weights, no wall-clock reads.
#[must_use]
pub fn run_rank_eval_on(
    entries: &[MemoryEntry],
    expectations: &[RankExpectation],
) -> Vec<RankOutcome> {
    let store = match MemoryStore::in_memory() {
        Ok(s) => s,
        Err(_) => {
            return expectations
                .iter()
                .map(|e| RankOutcome {
                    name: e.name.clone(),
                    score: 0.0,
                    actual_first: Vec::new(),
                    expected_first: e.expected_first.clone(),
                })
                .collect();
        }
    };
    for e in entries {
        // Fixtures must never fail to seed; a failed seed is a broken eval,
        // surfaced as score 0.0 below via the missing hits. (No unwrap in
        // library code — the caller checks `passed()`.)
        let _ = store.upsert(e);
    }
    expectations
        .iter()
        .map(|exp| {
            let mut query = RecallQuery::at(exp.query.clone(), FIXTURE_NOW);
            query.tags = exp.tags.clone();
            let actual: Vec<String> = match store.recall_scored(&query, 10) {
                Ok(hits) => hits.iter().map(|h| h.entry.text.clone()).collect(),
                Err(_) => Vec::new(),
            };
            let actual_first: Vec<String> = actual
                .iter()
                .take(exp.expected_first.len())
                .cloned()
                .collect();
            let matched = exp
                .expected_first
                .iter()
                .zip(actual_first.iter())
                .filter(|(a, b)| a == b)
                .count();
            let score = if exp.expected_first.is_empty() {
                1.0
            } else {
                matched as f32 / exp.expected_first.len() as f32
            };
            RankOutcome {
                name: exp.name.clone(),
                score,
                actual_first,
                expected_first: exp.expected_first.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_rank_eval_passes_exactly() {
        let outcomes = run_rank_eval();
        assert_eq!(outcomes.len(), 3);
        for o in &outcomes {
            assert!(
                o.passed(),
                "{}: got {:?}, want {:?}",
                o.name,
                o.actual_first,
                o.expected_first
            );
            assert_eq!(o.score, 1.0);
        }
    }

    #[test]
    fn rank_eval_is_deterministic_across_runs() {
        let a = run_rank_eval();
        let b = run_rank_eval();
        assert_eq!(a, b);
    }

    #[test]
    fn rank_eval_detects_regression_when_freshness_is_stripped() {
        // Same texts but the two lessons swapped in recency: expectation 3
        // must now fail, proving the eval actually measures recency.
        let mut entries = fixture_entries();
        for e in &mut entries {
            if e.text == "run clippy tests" {
                e.last_used_at = FIXTURE_NOW - 90 * DAY;
            }
            if e.text == "always run cargo clippy before committing" {
                e.last_used_at = FIXTURE_NOW;
            }
        }
        let outcomes = run_rank_eval_on(&entries, &rank_expectations());
        let lesson = outcomes
            .iter()
            .find(|o| o.name == "rank-lesson-by-recency")
            .expect("scenario");
        assert!(
            !lesson.passed(),
            "swapped recency must break the expectation: {lesson:?}"
        );
    }
}
