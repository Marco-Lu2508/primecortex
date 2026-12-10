//! Pure hybrid ranking: combine FTS relevance, recency, confidence and tag
//! overlap into one deterministic score. No I/O, no clock reads — the caller
//! passes `now`, so tests are exact reproducible fixtures.

/// Tunable weights for the hybrid score. Weights are not required to sum to
/// 1.0; the combined score is clamped to `[0, 1]` in [`score_hit`].
///
/// Production defaults: `entity` (0.5) and `utility` (0.25) are active —
/// entries without entity links get a 0.0 entity term and unscored
/// entries share the neutral utility 0.5, so both terms only ever
/// separate entries that carry links/scores. `sigmoid_bm25` stays
/// opt-in and `fusion` defaults to the weighted sum.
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
    /// Weight of the embedding cosine-similarity term. `0.0` (default)
    /// disables the vector term entirely: ranking stays exactly the
    /// FTS/confidence/recency hybrid. When a query vector is present
    /// and entries carry embeddings, a positive weight mixes vector
    /// similarity in (entries without an embedding score 0.0 here).
    pub vector: f32,
    /// Weight of the 1-hop graph term: neighbours of strong hits get a
    /// bonus proportional to edge weight × seed relevance. Default
    /// `0.15` (active), but the term is exactly `0.0` when the store
    /// holds no edges — bit-stable back-compat. Set `0.0` to disable
    /// graph expansion entirely.
    pub graph: f32,
    /// Weight of the entity-boost term (Mem0-style): an entry linked to
    /// a query entity (`entity:<name>` tags materialised as
    /// `memory_entity_links`) gets [`entity_boost`] added in proportion.
    /// Default `0.5` (active); `0.0` disables it entirely (the term
    /// contributes exactly `0.0`). A positive weight only lifts entries that already passed
    /// the text/vector floors of the recall that produced them.
    pub entity: f32,
    /// Weight of the MemRL utility term: the entry's learned `q_utility`
    /// (neutral `0.5` when never scored) blended into the total.
    /// Default `0.25` (active); `0.0` disables it entirely.
    pub utility: f32,
    /// How component rankings fuse into the final order. Default
    /// [`FusionMode::WeightedSum`] keeps the historical weighted-sum
    /// path bit-identical; [`FusionMode::Rrf`] re-ranks the candidates
    /// by reciprocal-rank fusion ([`rrf_fuse`], k = 60) over the total,
    /// text, recency (and vector, when active) rankings.
    pub fusion: FusionMode,
    /// Opt-in BM25 normalisation: `false` (default) keeps the linear
    /// best-hit scaling ([`normalize_bm25`]); `true` switches the text
    /// term to the query-length-adaptive sigmoid
    /// ([`normalize_bm25_sigmoid`]).
    pub sigmoid_bm25: bool,
}

/// How the per-term scores of hybrid recall fuse into one ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FusionMode {
    /// Weighted sum of the score parts ([`combine`]) — the historical path.
    #[default]
    WeightedSum,
    /// Reciprocal-rank fusion over the component rankings ([`rrf_fuse`]).
    Rrf,
}

impl Default for RankWeights {
    fn default() -> Self {
        Self {
            text: 0.55,
            recency: 0.25,
            confidence: 0.15,
            tag: 0.05,
            vector: 0.0,
            graph: 0.15,
            entity: 0.5,
            utility: 0.25,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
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
    /// Optional embedding of `query` (produced by an `Embedder`, see
    /// `primecortex-provider::embeddings`). `None` (default) keeps
    /// recall purely FTS-based; `Some` mixes cosine similarity in when
    /// [`RankWeights::vector`] is positive and also surfaces strong
    /// vector hits that FTS missed.
    pub query_vector: Option<Vec<f32>>,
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
            query_vector: None,
        }
    }

    /// Attach the query embedding (enables the vector term when the
    /// weights opt in via [`RankWeights::vector`]).
    #[must_use]
    pub fn with_query_vector(mut self, vector: Vec<f32>) -> Self {
        self.query_vector = Some(vector);
        self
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
    /// Embedding similarity in `[0, 1]`: cosine mapped from `[-1, 1]` via
    /// `(c + 1) / 2`. `0.0` when the entry has no embedding, the query has
    /// no vector, or the dimensions mismatch.
    pub vector: f32,
    /// 1-hop graph bonus in `[0, 1]`: strongest incoming/outgoing edge
    /// (weight × seed relevance) from any pre-expansion hit. `0.0` for
    /// seeds themselves' own term and whenever no edges exist.
    pub graph: f32,
    /// Entity boost in `[0, 0.5]` (see [`entity_boost`]): `0.0` unless the
    /// entry links to a query entity *and* [`RankWeights::entity`] is
    /// positive on the caller side (the store only fills this then).
    pub entity: f32,
    /// Learned utility `q_utility` in `[0, 1]` (neutral `0.5` when the
    /// entry was never scored). Only affects the total when
    /// [`RankWeights::utility`] is positive.
    pub utility: f32,
    /// Weighted combination clamped to `[0, 1]`.
    pub total: f32,
}

/// Recency term: `0.5 ^ (age / half_life)`, with an extra decay multiplier
/// beyond twice the half-life: from `age > 2 * half_life` the score is
/// multiplied by `clamp(2 * half_life / age, 0.3, 1.5)` — stale entries
/// sink faster than pure exponential decay, floored at `0.3×` so ancient
/// but relevant entries never vanish from ranking entirely. Ages within
/// the first two half-lives (multiplier `1.0`) — and therefore every
/// historical fixture — score exactly as before. A future
/// `last_used_at` (clock skew) counts as just-used (1.0); a non-positive
/// half-life means "no decay" scoring only by the other terms via a 0.5
/// neutral value.
#[must_use]
pub fn recency_score(last_used_at: i64, now: i64, half_life_secs: i64) -> f32 {
    if half_life_secs <= 0 {
        return 0.5;
    }
    let age = (now - last_used_at).max(0) as f32;
    let half_lives = age / half_life_secs as f32;
    let base = 0.5f32.powf(half_lives);
    let beyond_double = if half_lives <= 2.0 {
        1.0
    } else {
        (2.0 / half_lives).clamp(0.3, 1.5)
    };
    (base * beyond_double).clamp(0.0, 1.0)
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

/// Sigmoid parameters `(midpoint, steepness)` for
/// [`normalize_bm25_sigmoid`], adapted to the query length in terms
/// (Mem0-style table): short queries tolerate weaker matches (lower
/// midpoint, steeper transition), longer queries demand proportionally
/// more of the best hit before the relevance saturates.
#[must_use]
pub fn sigmoid_bm25_params(query_term_count: usize) -> (f64, f64) {
    match query_term_count {
        0..=2 => (0.30, 6.0),
        3..=4 => (0.40, 5.0),
        _ => (0.50, 4.0),
    }
}

/// Sigmoid BM25 normalisation (opt-in via [`RankWeights::sigmoid_bm25`]):
/// like [`normalize_bm25`] the best hit maps to `1.0` and a collapsed
/// corpus (best ≈ 0) yields all-`1.0`, but the relevance curve between
/// them follows a sigmoid over the linearly scaled score instead of a
/// straight line — mid-tier hits separate from near-misses more gently,
/// so recency/confidence get a fairer say below the top hit. The
/// sigmoid is renormalised so `0.0 → 0.0` and `best → 1.0`, keeping the
/// term in `[0, 1]` and monotone in the raw score.
#[must_use]
pub fn normalize_bm25_sigmoid(raw: &[f64], query_term_count: usize) -> Vec<f32> {
    let rel: Vec<f64> = raw.iter().map(|&v| (-v).max(0.0)).collect();
    let best = rel.iter().copied().fold(0.0f64, f64::max);
    if best <= f64::EPSILON {
        return raw.iter().map(|_| 1.0).collect();
    }
    let (midpoint, steepness) = sigmoid_bm25_params(query_term_count.max(1));
    let sigmoid = |x: f64| 1.0 / (1.0 + (-steepness * (x - midpoint)).exp());
    let (lo, hi) = (sigmoid(0.0), sigmoid(1.0));
    let span = hi - lo;
    if span <= f64::EPSILON {
        return rel.iter().map(|&v| (v / best) as f32).collect();
    }
    rel.iter()
        .map(|&v| (((sigmoid(v / best) - lo) / span) as f32).clamp(0.0, 1.0))
        .collect()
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
        + weights.tag * parts.tag
        + weights.vector * parts.vector
        + weights.graph * parts.graph
        + weights.entity * parts.entity
        + weights.utility * parts.utility;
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
    score_hit_with_vector(text_rel, confidence, last_used_at, tag, query, None)
}

/// Like [`score_hit`] but with the entry's cosine similarity to the query
/// vector (`None` = no vector signal, term stays 0.0). The raw cosine in
/// `[-1, 1]` maps to `[0, 1]` via `(c + 1) / 2` so it composes with the
/// other `[0, 1]` terms under [`combine`].
#[must_use]
pub fn score_hit_with_vector(
    text_rel: f32,
    confidence: f32,
    last_used_at: i64,
    tag: f32,
    query: &RecallQuery,
    cosine: Option<f32>,
) -> ScoreParts {
    let vector = cosine.map_or(0.0, |c| ((c.clamp(-1.0, 1.0) + 1.0) / 2.0).clamp(0.0, 1.0));
    let parts = ScoreParts {
        text: text_rel.clamp(0.0, 1.0),
        recency: recency_score(last_used_at, query.now, query.half_life_secs),
        confidence: confidence.clamp(0.0, 1.0),
        tag: tag.clamp(0.0, 1.0),
        vector,
        graph: 0.0,
        // Entity/utility are entry-side signals the store fills in after
        // scoring (see `rescore_with_entity_utility`); neutral here
        // (utility 0.5 = "never scored") so pure score_hit callers keep
        // the historical result when the weights opt out (0.0).
        entity: 0.0,
        utility: 0.5,
        total: 0.0,
    };
    let total = combine(&parts, &query.weights);
    ScoreParts { total, ..parts }
}

/// Re-score one entry with a graph bonus and/or a contradiction-decayed
/// confidence: `total` becomes `combine(parts with graph)` and the
/// confidence part reflects `effective_confidence_value` (already
/// decayed by the caller). Pure; used by the store after edge expansion.
#[must_use]
pub fn rescore_with_graph(
    mut parts: ScoreParts,
    graph_bonus: f32,
    effective_confidence_value: f32,
    weights: &RankWeights,
) -> ScoreParts {
    parts.graph = graph_bonus.clamp(0.0, 1.0);
    parts.confidence = effective_confidence_value.clamp(0.0, 1.0);
    parts.total = combine(&parts, weights);
    parts
}

/// Re-score one entry with its entity boost and learned utility filled in:
/// `entity`/`utility` parts are set (clamped) and `total` recomputed via
/// [`combine`]. Pure; used by the store when [`RankWeights::entity`] or
/// [`RankWeights::utility`] is positive. With both weights at `0.0` the
/// total is unchanged.
#[must_use]
pub fn rescore_with_entity_utility(
    mut parts: ScoreParts,
    entity_boost_value: f32,
    q_utility: f32,
    weights: &RankWeights,
) -> ScoreParts {
    parts.entity = entity_boost_value.clamp(0.0, 1.0);
    parts.utility = q_utility.clamp(0.0, 1.0);
    parts.total = combine(&parts, weights);
    parts
}

/// Mem0-style entity boost for one entry: `match * 0.5 / (1 + 0.001 *
/// (n_linked - 1)^2)`, where `match_weight` is the strongest entity-link
/// weight connecting the entry to a query entity (1.0 for the primary
/// entity, 0.3 for the rest — see [`entry_entity_links`]) and `n_linked`
/// is how many entity links the entry carries in total. The quadratic
/// denominator only dampens entries linked to *many* entities (hub
/// entries match everything and should not win by that alone): one link
/// keeps the full `match * 0.5`, eleven links still keep ~91% of it.
/// Pure; the caller decides eligibility (text/vector floor) and the
/// [`RankWeights::entity`] weight scales the result into the total.
#[must_use]
pub fn entity_boost(match_weight: f32, n_linked: usize) -> f32 {
    let m = match_weight.clamp(0.0, 1.0);
    if m <= 0.0 {
        return 0.0;
    }
    let extra = n_linked.saturating_sub(1) as f32;
    (m * 0.5 / (1.0 + 0.001 * extra * extra)).clamp(0.0, 0.5)
}

/// Best (maximum) link weight between an entry's `(entity_tag, weight)`
/// links and the query entities extracted by [`extract_query_entities`].
/// Tags may carry the `entity:` prefix or not; comparison is
/// case-insensitive on the bare entity name. `0.0` when nothing matches.
#[must_use]
pub fn entity_match_weight(links: &[(String, f32)], query_entities: &[String]) -> f32 {
    let mut best = 0.0f32;
    for (tag, weight) in links {
        let name = tag
            .strip_prefix("entity:")
            .unwrap_or(tag.as_str())
            .to_lowercase();
        if query_entities.iter().any(|q| q == &name) && *weight > best {
            best = *weight;
        }
    }
    best
}

/// Entity links to materialise for one entry at upsert time, derived from
/// its `entity:<name>` tags: returns `(entity:<lowercased name>, weight)`
/// pairs where the entity occurring *first in the entry text* weighs
/// `1.0` and every other linked entity `0.3` (if no linked entity occurs
/// in the text at all, all weigh `0.3`). Duplicated tags (case-insensitive)
/// collapse to one link. Tags without the `entity:` prefix are ignored —
/// entity linking stays opt-in via tags, exactly as profile extraction
/// writes them.
#[must_use]
pub fn entry_entity_links(tags: &[String], text: &str) -> Vec<(String, f32)> {
    let lowered_text = text.to_lowercase();
    let mut names: Vec<String> = Vec::new();
    for tag in tags {
        let Some(rest) = tag
            .to_lowercase()
            .strip_prefix("entity:")
            .map(str::to_owned)
        else {
            continue;
        };
        let name = rest.trim().to_owned();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    // Primary entity = earliest occurrence in the text. `find` on the
    // lowercased text keeps this a plain substring heuristic (documented
    // as such — no tokenisation, no NLP).
    let mut primary: Option<usize> = None;
    let mut primary_pos = usize::MAX;
    for (idx, name) in names.iter().enumerate() {
        if let Some(pos) = lowered_text.find(name.as_str())
            && pos < primary_pos
        {
            primary_pos = pos;
            primary = Some(idx);
        }
    }
    names
        .into_iter()
        .enumerate()
        .map(|(idx, name)| {
            let weight = if primary == Some(idx) { 1.0 } else { 0.3 };
            (format!("entity:{name}"), weight)
        })
        .collect()
}

/// Extract entity candidates from a recall *query* by a local heuristic
/// (the memory crate deliberately does not depend on core's profile
/// extractor): explicit `entity:<name>` tokens, quoted terms, and
/// capitalised word sequences. A lone capitalised word as the very first
/// token is skipped (sentence-opener heuristic: "What about Alpha?" —
/// `What` is not an entity, `Alpha` is; a capitalised *run* of ≥2 words
/// always counts, even at the start). Lowercased, deduplicated, capped
/// at 10. This mirrors the profile-side extraction in spirit so `entity:`
/// tags written by profile extraction are found again here.
#[must_use]
pub fn extract_query_entities(text: &str) -> Vec<String> {
    const MAX_QUERY_ENTITIES: usize = 10;
    let mut out: Vec<String> = Vec::new();
    let push = |candidate: &str, out: &mut Vec<String>| {
        let cleaned: String = candidate
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
            .to_owned();
        if cleaned.len() < 2 {
            return;
        }
        let name = cleaned.to_lowercase();
        if !out.contains(&name) && out.len() < MAX_QUERY_ENTITIES {
            out.push(name);
        }
    };
    // Explicit entity: tokens first (author-marked, highest precision).
    for token in text.split_whitespace() {
        if let Some(rest) = token
            .to_lowercase()
            .strip_prefix("entity:")
            .map(str::to_owned)
        {
            push(&rest, &mut out);
        }
    }
    // Quoted terms (explicitly marked).
    let mut quoted = String::new();
    let mut in_quote = false;
    for c in text.chars() {
        if c == '"' || c == '\'' || c == '`' {
            if in_quote {
                push(&quoted, &mut out);
                quoted.clear();
            }
            in_quote = !in_quote;
        } else if in_quote {
            quoted.push(c);
        }
    }
    // Capitalised sequences.
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i].trim_matches(|c: char| !c.is_alphanumeric());
        let capitalised = word.chars().next().is_some_and(char::is_uppercase);
        if capitalised {
            let mut j = i + 1;
            let mut phrase = word.to_owned();
            while j < words.len() {
                let next = words[j].trim_matches(|c: char| !c.is_alphanumeric());
                if next.chars().next().is_some_and(char::is_uppercase) {
                    phrase.push(' ');
                    phrase.push_str(next);
                    j += 1;
                } else {
                    break;
                }
            }
            // Skip a sentence-opener single word at position 0.
            if !(i == 0 && j == i + 1) {
                push(&phrase, &mut out);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// MemRL-style utility update: `Q <- Q + 0.1 * (r - Q)`, clamped to
/// `[0, 1]`. `current = None` (never scored) starts from the neutral
/// `0.5`; a `NaN` reward counts as `0.0` (a broken outcome signal must
/// not poison the estimate). Pure; the store persists the result.
#[must_use]
pub fn utility_update(current: Option<f32>, reward: f32) -> f32 {
    let q = current.unwrap_or(0.5).clamp(0.0, 1.0);
    let r = if reward.is_nan() { 0.0 } else { reward };
    (q + 0.1 * (r - q)).clamp(0.0, 1.0)
}

/// Reciprocal-rank fusion of several rankings over the same items:
/// each item scores `sum over lists of 1 / (k + rank)` with 1-based
/// ranks (absent from a list contributes nothing). `k = 60` is the
/// standard constant (damps the top-of-list spike so a #1 in one list
/// cannot dominate); `k <= 0` falls back to `60.0`. Returns `(item,
/// score)` pairs sorted by fused score descending (ties broken by first
/// appearance, so the result is deterministic). Pure — the store builds
/// the component rankings (total / text / recency / vector) and calls
/// this when [`RankWeights::fusion`] is [`FusionMode::Rrf`].
#[must_use]
pub fn rrf_fuse<T: Clone + Eq + std::hash::Hash>(rankings: &[&[T]], k: f64) -> Vec<(T, f64)> {
    let k = if k <= 0.0 { 60.0 } else { k };
    let mut scores: std::collections::HashMap<T, f64> = std::collections::HashMap::new();
    let mut first_seen: std::collections::HashMap<T, usize> = std::collections::HashMap::new();
    let mut order = 0usize;
    for list in rankings {
        for (idx, item) in list.iter().enumerate() {
            let rank = (idx + 1) as f64;
            *scores.entry(item.clone()).or_insert(0.0) += 1.0 / (k + rank);
            if !first_seen.contains_key(item) {
                first_seen.insert(item.clone(), order);
                order += 1;
            }
        }
    }
    let mut fused: Vec<(T, f64)> = scores.into_iter().collect();
    fused.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                first_seen
                    .get(&a.0)
                    .copied()
                    .unwrap_or(usize::MAX)
                    .cmp(&first_seen.get(&b.0).copied().unwrap_or(usize::MAX))
            })
    });
    fused
}

/// Cosine similarity in `[-1, 1]`; `0.0` for empty, mismatched-dimension
/// or zero-norm inputs (never `NaN`). Pure mirror of
/// `primecortex_provider::embeddings::cosine_similarity` — kept local so
/// this crate stays free of the HTTP/provider dependency.
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0f32;
    let mut norm_a = 0f32;
    let mut norm_b = 0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom <= f32::EPSILON {
        return 0.0;
    }
    (dot / denom).clamp(-1.0, 1.0)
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
    /// Raw cosine similarity to the query vector in `[-1, 1]`; `Some`
    /// only when the query carried a vector and the entry has an
    /// embedding of matching dimension.
    pub cosine: Option<f32>,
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

/// Polarity heuristic for contradiction decay (honestly a heuristic):
/// returns `Some(true)` when the text reads affirmative, `Some(false)`
/// when it contains a negating word/verb (`never`, `not`, `no`,
/// `nicht`, `kein*`, `nie`), `None` when no signal exists. Texts are
/// tokenized on non-alphanumerics after lowercasing; a negating token
/// anywhere flips the polarity — crude, documented, and only ever
/// used to *lower* the older entry's confidence, never to delete.
#[must_use]
pub fn text_polarity(text: &str) -> Option<bool> {
    let lowered = text.to_lowercase();
    let mut saw_any = false;
    for token in lowered.split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        if is_negating_token(token) {
            return Some(false);
        }
        saw_any = true;
    }
    if saw_any { Some(true) } else { None }
}

/// Negating tokens for [`text_polarity`] (English + German basics).
/// `kein*` covers `kein/keine/keinen/keinem/keiner` via prefix.
#[must_use]
pub fn is_negating_token(token: &str) -> bool {
    matches!(
        token,
        "never"
            | "not"
            | "no"
            | "none"
            | "cannot"
            | "cant"
            | "dont"
            | "doesnt"
            | "isnt"
            | "wont"
            | "shouldnt"
            | "mustnt"
            | "nirgends"
            | "nichts"
            | "niemals"
            | "nie"
            | "nicht"
            | "kein"
            | "keine"
            | "keinen"
            | "keinem"
            | "keiner"
            | "keines"
    ) || token.starts_with("kein")
}

/// Whether two texts contradict under the polarity heuristic: same
/// subject matter (shared normalized tokens) but opposite polarity.
/// Requires a non-empty token overlap so unrelated negated notes do
/// not decay each other. Honest heuristic — see [`text_polarity`].
#[must_use]
pub fn texts_contradict(a: &str, b: &str) -> bool {
    let (Some(pa), Some(pb)) = (text_polarity(a), text_polarity(b)) else {
        return false;
    };
    if pa == pb {
        return false;
    }
    let ta: std::collections::HashSet<String> = normalized_tokens(a);
    let tb: std::collections::HashSet<String> = normalized_tokens(b);
    // Ignore negating tokens themselves in the overlap (they differ by
    // construction); require at least 2 shared content tokens.
    let shared = ta
        .iter()
        .filter(|t| tb.contains(*t) && !is_negating_token(t))
        .count();
    shared >= 2
}

fn normalized_tokens(text: &str) -> std::collections::HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Confidence multiplier an older entry suffers when a newer entry
/// contradicts it: `0.5` per contradicting newer entry (compounded,
/// floored at `0.05`). Pure helper for [`crate::store`].
#[must_use]
pub fn contradiction_decay_factor(contradictors: usize) -> f32 {
    if contradictors == 0 {
        return 1.0;
    }
    let mut factor = 1.0f32;
    for _ in 0..contradictors {
        factor *= 0.5;
    }
    factor.max(0.05)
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
            query_vector: None,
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
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.0,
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
            vector: 2.0,
            graph: 2.0,
            entity: 2.0,
            utility: 2.0,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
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
    fn vector_term_maps_cosine_and_weights_in() {
        let mut query = q(RankWeights::default());
        query.weights.vector = 0.5;
        let with = score_hit_with_vector(0.5, 0.5, NOW, 0.0, &query, Some(1.0));
        let without = score_hit(0.5, 0.5, NOW, 0.0, &query);
        assert!((with.vector - 1.0).abs() < 1e-6);
        assert_eq!(without.vector, 0.0);
        assert!(with.total > without.total);
        // Opposite vector -> mapped 0.0, no boost.
        let opposite = score_hit_with_vector(0.5, 0.5, NOW, 0.0, &query, Some(-1.0));
        assert_eq!(opposite.vector, 0.0);
        assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0]), 0.0);
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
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

    #[test]
    fn recency_beyond_double_half_life_decays_faster_with_floor() {
        // Within 2 half-lives: unchanged (60d at 30d half-life = 0.25).
        assert!((recency_score(NOW - 60 * DAY, NOW, 30 * DAY) - 0.25).abs() < 1e-6);
        // 3 half-lives: pure decay 0.125 × clamp(2/3, 0.3, 1.5) ≈ 0.0833.
        let three = recency_score(NOW - 90 * DAY, NOW, 30 * DAY);
        assert!((three - 0.125 * (2.0 / 3.0)).abs() < 1e-6, "3HL: {three}");
        // 20 half-lives: multiplier floored at 0.3 (2/20 = 0.1 < 0.3).
        let twenty = recency_score(NOW - 600 * DAY, NOW, 30 * DAY);
        let expected = 0.5f32.powi(20) * 0.3;
        assert!(
            (twenty - expected).abs() < 1e-12,
            "20HL: {twenty} vs {expected}"
        );
    }

    #[test]
    fn sigmoid_bm25_is_monotone_and_query_adaptive() {
        let sig = normalize_bm25_sigmoid(&[-10.0, -5.0, 0.0], 1);
        assert!((sig[0] - 1.0).abs() < 1e-6, "best hit stays 1.0: {sig:?}");
        assert!(sig[2].abs() < 1e-6, "no match stays 0.0: {sig:?}");
        assert!(
            sig[1] > 0.5 && sig[1] < 1.0,
            "midpoint lifted by sigmoid: {sig:?}"
        );
        // Linear would give exactly 0.5 here; the sigmoid (midpoint 0.3
        // for short queries) maps the half-best hit above that.
        assert!((sig[1] - 0.5).abs() > 0.05, "differs from linear: {sig:?}");
        // Collapsed corpus behaves like the linear path (all 1.0).
        assert_eq!(normalize_bm25_sigmoid(&[0.0, 0.0], 3), vec![1.0, 1.0]);
        // Midpoint rises with query length.
        assert!(sigmoid_bm25_params(1).0 < sigmoid_bm25_params(9).0);
        assert!(sigmoid_bm25_params(3).0 < sigmoid_bm25_params(9).0);
    }

    #[test]
    fn entity_boost_formula_and_weight_gating() {
        assert!((entity_boost(1.0, 1) - 0.5).abs() < 1e-6);
        assert!((entity_boost(0.3, 1) - 0.15).abs() < 1e-6);
        assert_eq!(entity_boost(0.0, 5), 0.0);
        // 11 linked entities: 0.5 / (1 + 0.001 * 10^2) = 0.5 / 1.1.
        assert!((entity_boost(1.0, 11) - 0.5 / 1.1).abs() < 1e-6);

        let query = q(RankWeights {
            entity: 0.0,
            utility: 0.0,
            ..RankWeights::default()
        });
        let base = score_hit(0.5, 0.5, NOW, 0.0, &query);
        // Zero entity/utility weights: rescoring must not move the
        // total at all (production defaults 0.5/0.25 blend actively).
        let neutral = rescore_with_entity_utility(base, 0.5, 1.0, &query.weights);
        assert!((neutral.total - base.total).abs() < 1e-9);
        // Positive weights blend the new terms in proportion.
        let weighted = RankWeights {
            entity: 0.2,
            utility: 0.1,
            ..RankWeights::default()
        };
        let boosted = rescore_with_entity_utility(base, 0.5, 1.0, &weighted);
        let expected = base.total + 0.2 * 0.5 + 0.1 * 1.0;
        assert!(
            (boosted.total - expected.min(1.0)).abs() < 1e-6,
            "{boosted:?}"
        );
        assert!(boosted.entity > 0.0 && boosted.utility > 0.9);
    }

    #[test]
    fn query_entity_extraction_heuristic() {
        // Sentence opener skipped, capitalised runs kept.
        let got = extract_query_entities("What about Alice Smith and Acme Corp deployed?");
        assert!(got.contains(&"alice smith".to_owned()), "{got:?}");
        assert!(got.contains(&"acme corp".to_owned()), "{got:?}");
        assert!(!got.contains(&"what".to_owned()), "{got:?}");
        // Explicit entity: tokens and quoted terms.
        let got = extract_query_entities("entity:StackB rollout of \"Blue Green\"");
        assert!(got.contains(&"stackb".to_owned()), "{got:?}");
        assert!(got.contains(&"blue green".to_owned()), "{got:?}");
        // Single mid-sentence capitalised word counts.
        let got = extract_query_entities("deploy Alpha server please");
        assert_eq!(got, vec!["alpha".to_owned()]);
        // Nothing capitalised, nothing quoted: no entities.
        assert!(extract_query_entities("restart the server").is_empty());
    }

    #[test]
    fn entry_entity_links_weight_first_in_text_full() {
        let tags = vec![
            "entity:Alpha".to_owned(),
            "entity:Beta".to_owned(),
            "project:x".to_owned(),
            "ENTITY:alpha".to_owned(),
        ];
        let links = entry_entity_links(&tags, "Beta launched Alpha today");
        assert_eq!(
            links,
            vec![
                ("entity:alpha".to_owned(), 0.3),
                ("entity:beta".to_owned(), 1.0),
            ],
            "earliest entity in text is primary, duplicates collapse"
        );
        // No linked entity occurs in the text: all secondary.
        let links = entry_entity_links(&["entity:Gamma".to_owned()], "unrelated words here");
        assert_eq!(links, vec![("entity:gamma".to_owned(), 0.3)]);
        // Match weight picks the strongest matching link.
        let links = vec![("entity:alpha".to_owned(), 0.3), ("Beta".to_owned(), 1.0)];
        assert_eq!(
            entity_match_weight(&links, &["alpha".to_owned(), "beta".to_owned()]),
            1.0
        );
        assert_eq!(entity_match_weight(&links, &["missing".to_owned()]), 0.0);
    }

    #[test]
    fn utility_update_learns_toward_reward() {
        // None starts at neutral 0.5.
        assert!((utility_update(None, 1.0) - 0.55).abs() < 1e-6);
        assert!((utility_update(None, 0.0) - 0.45).abs() < 1e-6);
        // Iterates toward the reward, clamped to [0, 1].
        assert!((utility_update(Some(0.55), 1.0) - 0.595).abs() < 1e-6);
        assert_eq!(utility_update(Some(1.0), 5.0), 1.0);
        assert_eq!(utility_update(Some(0.0), -3.0), 0.0);
        // NaN reward counts as 0.0 instead of poisoning Q.
        assert!((utility_update(Some(0.5), f32::NAN) - 0.45).abs() < 1e-6);
    }

    #[test]
    fn rrf_fuse_orders_by_reciprocal_rank() {
        // b: 1/62 + 1/61, a: 1/61 + 1/63, c: 1/63 + 1/62  =>  b > a > c.
        let fused = rrf_fuse(&[&[0, 1, 2], &[1, 2, 0]], 60.0);
        let ids: Vec<i32> = fused.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 0, 2]);
        let expected_b = 1.0 / 62.0 + 1.0 / 61.0;
        assert!((fused[0].1 - expected_b).abs() < 1e-12, "{fused:?}");
        // Single list: strict input order.
        let fused = rrf_fuse(&[&["x", "y", "z"]], 60.0);
        assert_eq!(
            fused.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec!["x", "y", "z"]
        );
        // k <= 0 falls back to 60.
        assert_eq!(rrf_fuse(&[&[1, 2]], 0.0), rrf_fuse(&[&[1, 2]], 60.0));
        // Empty inputs fuse to nothing (no panic).
        assert!(rrf_fuse::<i32>(&[], 60.0).is_empty());
        assert!(rrf_fuse::<i32>(&[&[]], 60.0).is_empty());
    }
}
