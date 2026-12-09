//! Pure hybrid ranking: combine FTS relevance, recency, confidence and tag
//! overlap into one deterministic score. No I/O, no clock reads — the caller
//! passes `now`, so tests are exact reproducible fixtures.

/// Tunable weights for the hybrid score. Weights are not required to sum to
/// 1.0; the combined score is clamped to `[0, 1]` in [`score_hit`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankWeights {
    /// Weight of the normalized text-relevance term (FTS5 bm25, best hit = 1.0).
    pub text: f32,
    /// Weight of the recency term (exponential decay from `last_used_at`).
    pub recency: f32,
    /// Weight of the stored confidence term (0.0–1.0).
    pub confidence: f32,
    /// Weight of the tag-overlap term (filter tags present on the entry).
    pub tag: f32,
}

impl Default for RankWeights {
    fn default() -> Self {
        Self {
            text: 0.55,
            recency: 0.25,
            confidence: 0.15,
            tag: 0.05,
        }
    }
}

/// One recall query: the free-text query plus optional tag filter and weights.
///
/// `tags` acts as a *filter* (an entry must carry at least one of them when
/// the list is non-empty) and also feeds the small tag-overlap term.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallQuery {
    /// Free-text query; empty means "recent entries" (no FTS match).
    pub query: String,
    /// Required tags (any-of). Empty = no tag filter.
    pub tags: Vec<String>,
    /// Ranking weights.
    pub weights: RankWeights,
    /// Half-life of the recency decay in seconds (default 30 days).
    pub half_life_secs: i64,
    /// Reference time (unix seconds) the recency term is measured against.
    pub now: i64,
}

impl RecallQuery {
    /// A query evaluated at `now` with default weights and a 30-day half-life.
    #[must_use]
    pub fn at(query: impl Into<String>, now: i64) -> Self {
        Self {
            query: query.into(),
            tags: Vec::new(),
            weights: RankWeights::default(),
            half_life_secs: 30 * 24 * 3600,
            now,
        }
    }
}

/// Ingredients of one entry's hybrid score, kept separate so callers (and
/// tests) can see *why* an entry ranked where it did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreParts {
    /// Normalized FTS relevance in `[0, 1]` (best bm25 hit in the set = 1.0;
    /// 1.0 for empty-query recall, where there is no text match to rank by).
    pub text: f32,
    /// Recency in `[0, 1]`: 1.0 just used, halving every `half_life_secs`.
    pub recency: f32,
    /// Stored confidence clamped to `[0, 1]`.
    pub confidence: f32,
    /// Fraction of filter tags the entry carries, in `[0, 1]` (0 without tags).
    pub tag: f32,
    /// Weighted combination clamped to `[0, 1]`.
    pub total: f32,
}

/// Recency term: `0.5 ^ (age / half_life)`. A future `last_used_at` (clock
/// skew) counts as just-used (1.0); a non-positive half-life means "no decay"
/// scoring only by the other terms via a 0.5 neutral value.
#[must_use]
pub fn recency_score(last_used_at: i64, now: i64, half_life_secs: i64) -> f32 {
    if half_life_secs <= 0 {
        return 0.5;
    }
    let age = (now - last_used_at).max(0) as f32;
    0.5f32.powf(age / half_life_secs as f32)
}

/// Normalize raw bm25 values (more negative = better) so the best hit in the
/// set maps to 1.0 and the rest scale down proportionally. A set whose best
/// score is ~0 (tiny corpora make bm25 collapse) yields all-1.0: every hit is
/// equally (un)informative, so text must not decide the ranking there.
#[must_use]
pub fn normalize_bm25(raw: &[f64]) -> Vec<f32> {
    // bm25() returns negative scores (more negative = better match).
    let rel: Vec<f64> = raw.iter().map(|&v| (-v).max(0.0)).collect();
    let best = rel.iter().copied().fold(0.0f64, f64::max);
    if best <= f64::EPSILON {
        return raw.iter().map(|_| 1.0).collect();
    }
    rel.iter().map(|&v| (v / best) as f32).collect()
}

/// Fraction of `wanted` tags present on the entry (case-insensitive).
/// Empty `wanted` yields 0.0 (no tag signal, no tag points).
#[must_use]
pub fn tag_overlap(entry_tags: &[String], wanted: &[String]) -> f32 {
    if wanted.is_empty() {
        return 0.0;
    }
    let have: Vec<String> = entry_tags.iter().map(|t| t.to_lowercase()).collect();
    let hits = wanted
        .iter()
        .filter(|w| have.iter().any(|h| h == &w.to_lowercase()))
        .count();
    hits as f32 / wanted.len() as f32
}

/// Whether an entry passes the any-of tag filter (always true without tags).
#[must_use]
pub fn passes_tag_filter(entry_tags: &[String], wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    entry_tags
        .iter()
        .any(|t| wanted.iter().any(|w| w.eq_ignore_ascii_case(t)))
}

/// Combine the parts into the weighted total. Pure arithmetic; unit-tested
/// with deterministic fixtures.
#[must_use]
pub fn combine(parts: &ScoreParts, weights: &RankWeights) -> f32 {
    let total = weights.text * parts.text
        + weights.recency * parts.recency
        + weights.confidence * parts.confidence
        + weights.tag * parts.tag;
    total.clamp(0.0, 1.0)
}

/// Full score for one entry given its normalized text relevance.
#[must_use]
pub fn score_hit(
    text_rel: f32,
    confidence: f32,
    last_used_at: i64,
    tag: f32,
    query: &RecallQuery,
) -> ScoreParts {
    let parts = ScoreParts {
        text: text_rel.clamp(0.0, 1.0),
        recency: recency_score(last_used_at, query.now, query.half_life_secs),
        confidence: confidence.clamp(0.0, 1.0),
        tag: tag.clamp(0.0, 1.0),
        total: 0.0,
    };
    let total = combine(&parts, &query.weights);
    ScoreParts { total, ..parts }
}

/// An entry plus its score, as returned by hybrid recall.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredEntry<E> {
    /// The ranked entry.
    pub entry: E,
    /// Score breakdown.
    pub score: ScoreParts,
    /// Raw FTS bm25 (negative, more negative = better); `None` for
    /// empty-query recall where no text match happened.
    pub bm25: Option<f64>,
}

impl<E> ScoredEntry<E> {
    /// Sort key helper: total score descending.
    #[must_use]
    pub fn total(&self) -> f32 {
        self.score.total
    }
}

/// Decay factor for an entry that has not been used for `age_secs`:
/// `0.5 ^ (age / half_life)`, floored at `floor`.
#[must_use]
pub fn decay_factor(age_secs: i64, half_life_secs: i64, floor: f32) -> f32 {
    if half_life_secs <= 0 {
        return 1.0;
    }
    let age = age_secs.max(0) as f32;
    0.5f32.powf(age / half_life_secs as f32).max(floor)
}

/// Effective (decayed) confidence of an entry at `now`: stored confidence
/// scaled by the recency decay of its last use. This is what makes an old,
/// rarely-used entry lose ranking power without rewriting its stored value.
#[must_use]
pub fn effective_confidence(
    confidence: f32,
    last_used_at: i64,
    now: i64,
    half_life_secs: i64,
) -> f32 {
    (confidence.clamp(0.0, 1.0) * decay_factor(now - last_used_at, half_life_secs, 0.0))
        .clamp(0.0, 1.0)
}

/// Normalized text used for dedup: lowercase, collapse whitespace, strip
/// surrounding punctuation. Empty result means "no dedup key" (never deduped).
#[must_use]
pub fn normalize_text(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut last_was_space = true; // also trims leading whitespace/punct runs
    for ch in lowered.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_was_space = false;
        } else if !last_was_space {
            out.push(' ');
            last_was_space = true;
        }
    }
    out.trim_end().to_owned()
}

/// FTS5 MATCH expression for a free-text query: each term quoted (so user
/// input can never inject FTS5 syntax), joined with OR. Returns `None` for
/// an effectively-empty query (caller then falls back to recency listing).
#[must_use]
pub fn fts_match_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', " ")))
        .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn q(weights: RankWeights) -> RecallQuery {
        RecallQuery {
            query: "clippy".into(),
            tags: Vec::new(),
            weights,
            half_life_secs: 30 * DAY,
            now: NOW,
        }
    }

    #[test]
    fn recency_halves_every_half_life() {
        assert!((recency_score(NOW, NOW, 30 * DAY) - 1.0).abs() < 1e-6);
        assert!((recency_score(NOW - 30 * DAY, NOW, 30 * DAY) - 0.5).abs() < 1e-6);
        assert!((recency_score(NOW - 60 * DAY, NOW, 30 * DAY) - 0.25).abs() < 1e-6);
        // future timestamps (clock skew) count as just used
        assert_eq!(recency_score(NOW + DAY, NOW, 30 * DAY), 1.0);
        // degenerate half-life -> neutral
        assert_eq!(recency_score(NOW - 10 * DAY, NOW, 0), 0.5);
    }

    #[test]
    fn normalize_bm25_best_hit_is_one() {
        assert_eq!(normalize_bm25(&[-10.0, -5.0, 0.0]), vec![1.0, 0.5, 0.0]);
        // collapsed bm25 (tiny corpus) -> still scales proportionally; the
        // store's filler-free fixtures rely on confidence/recency instead
        assert_eq!(normalize_bm25(&[-1e-6, -2e-6]), vec![0.5, 1.0]);
        assert!(normalize_bm25(&[]).is_empty());
    }

    #[test]
    fn combine_is_weighted_and_clamped() {
        let parts = ScoreParts {
            text: 1.0,
            recency: 0.5,
            confidence: 0.8,
            tag: 0.0,
            total: 0.0,
        };
        let w = RankWeights::default();
        let expected = w.text * 1.0 + w.recency * 0.5 + w.confidence * 0.8 + w.tag * 0.0;
        assert!((combine(&parts, &w) - expected).abs() < 1e-6);
        let greedy = RankWeights {
            text: 2.0,
            recency: 2.0,
            confidence: 2.0,
            tag: 2.0,
        };
        assert_eq!(combine(&parts, &greedy), 1.0);
    }

    #[test]
    fn recent_beats_stale_at_equal_text_and_confidence() {
        let query = q(RankWeights::default());
        let fresh = score_hit(0.8, 0.6, NOW, 0.0, &query);
        let stale = score_hit(0.8, 0.6, NOW - 90 * DAY, 0.0, &query);
        assert!(fresh.total > stale.total, "{fresh:?} vs {stale:?}");
        assert!(stale.recency < 0.13);
    }

    #[test]
    fn strong_text_beats_recency_when_text_dominates() {
        let query = q(RankWeights::default());
        let relevant_old = score_hit(1.0, 0.5, NOW - 60 * DAY, 0.0, &query);
        let weak_fresh = score_hit(0.1, 0.5, NOW, 0.0, &query);
        assert!(relevant_old.total > weak_fresh.total);
    }

    #[test]
    fn decay_lowers_effective_confidence() {
        let half = 30 * DAY;
        let fresh = effective_confidence(0.8, NOW, NOW, half);
        let month_old = effective_confidence(0.8, NOW - 30 * DAY, NOW, half);
        assert!((fresh - 0.8).abs() < 1e-6);
        assert!((month_old - 0.4).abs() < 1e-6);
        assert!(decay_factor(0, half, 0.0) == 1.0);
        assert!(decay_factor(365 * DAY, half, 0.05) >= 0.05);
    }

    #[test]
    fn normalize_text_collapses_case_space_and_punct() {
        assert_eq!(normalize_text("Always  run   CLIPPY!"), "always run clippy");
        assert_eq!(normalize_text("  ...hello, world.  "), "hello world");
        assert_eq!(normalize_text("!!!"), "");
        assert_eq!(normalize_text(""), "");
    }

    #[test]
    fn fts_query_quotes_terms_and_rejects_empty() {
        assert_eq!(
            fts_match_query("cargo clippy"),
            Some("\"cargo\" OR \"clippy\"".to_owned())
        );
        assert_eq!(fts_match_query("   "), None);
        assert_eq!(fts_match_query(""), None);
        // injection-shaped input stays quoted literal terms (no bare OR
        // operator can be smuggled in: every term is double-quoted)
        let q = fts_match_query("a\" OR secret").expect("terms");
        assert!(q.starts_with("\"a"));
        assert!(q.ends_with("\"secret\""));
        assert_eq!(q, "\"a \" OR \"OR\" OR \"secret\"");
    }

    #[test]
    fn tag_overlap_and_filter() {
        let entry = vec!["Project:X".to_owned(), "rust".to_owned()];
        let wanted = vec!["project:x".to_owned(), "missing".to_owned()];
        assert_eq!(tag_overlap(&entry, &wanted), 0.5);
        assert!(passes_tag_filter(&entry, &wanted));
        assert!(!passes_tag_filter(&entry, &["nope".to_owned()]));
        assert!(passes_tag_filter(&entry, &[]));
        assert_eq!(tag_overlap(&entry, &[]), 0.0);
    }
}
