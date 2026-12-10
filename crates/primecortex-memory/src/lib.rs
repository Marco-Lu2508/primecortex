//! Durable memory: SQLite store with hybrid recall and a knowledge graph.
//!
//! Recall combines FTS5 text relevance, recency decay, stored confidence and
//! tag overlap into one deterministic score (see [`rank`]). Upsert dedups on
//! normalized text + kind (a repeat sighting boosts confidence instead of
//! duplicating the row), and [`graph`] edges give the store a light
//! knowledge-graph foundation. Everything is local-first: one SQLite file,
//! no server, no network.

pub mod graph;
pub mod rank;
pub mod store;

pub use graph::{Relation, RelationKind};
pub use rank::{
    RankWeights, RecallQuery, ScoreParts, ScoredEntry, contradiction_decay_factor,
    cosine_similarity, decay_factor, effective_confidence, fts_match_query, is_negating_token,
    normalize_bm25, normalize_text, passes_tag_filter, recency_score, rescore_with_graph,
    score_hit, score_hit_with_vector, tag_overlap, text_polarity, texts_contradict,
};
pub use store::{DEDUP_BOOST, MemoryStore, REINFORCE_STEP};
