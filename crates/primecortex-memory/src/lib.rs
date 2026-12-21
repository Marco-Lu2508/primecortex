//! Durable memory: pure-Rust store with hybrid recall and a knowledge graph.
//!
//! Recall combines text relevance, recency decay, stored confidence and
//! tag overlap into one deterministic score (see [`rank`]). Upsert dedups on
//! normalized text + kind (a repeat sighting boosts confidence instead of
//! duplicating the row), and [`graph`] edges give the store a light
//! knowledge-graph foundation. Everything is local-first: one store file,
//! no server, no network.

pub mod episode_ops;
pub mod episodes;
pub mod expel;
pub mod fingerprint;
pub mod graph;
pub mod lesson_evidence;
pub mod lesson_generalise;
pub mod lesson_hygiene;
pub mod lesson_junk;
pub mod lesson_ledger;
pub mod lesson_ledger_expiry;
pub mod lesson_merge;
pub mod lesson_present;
pub mod lesson_quality_junk;
pub mod lesson_slots;
pub mod lesson_structure;
pub mod lesson_utility;
pub mod lesson_utility_ops;
pub mod lessons;
pub mod lessons_index;
#[cfg(test)]
mod lessons_index_tests;
pub mod lessons_quality;
pub mod lessons_scope;
pub mod playbook;
pub mod rank;
pub mod scope_seq;
pub mod scope_seq_ops;
pub mod store;
pub mod subject;
pub mod vector_acl;

pub use expel::{
    INSIGHT_START_COUNT, InsightOp, apply_insight_op, extract_insight_from_pair, pool_add,
};

pub use episodes::{EPISODE_RETENTION_DEFAULT, Episode, EpisodeOutcome};
pub use fingerprint::{
    fingerprint_hash16, fingerprint_scope_matches, is_fingerprint_scope, title_tokens,
    url_path_pattern, web_path_hash, web_path_probe, web_scope, web_title_hash, workspace_scope,
};
pub use graph::{Relation, RelationKind};
pub use lesson_evidence::{LessonEvidenceRow, record_lesson_evidence, tool_call_hash};
pub use lesson_generalise::{
    collapse_path_pattern, contrast_gated, generalise_lesson_text, role_slot,
    same_scope_recurrences,
};
pub use lesson_ledger::{
    REJECT_CANDIDATE, REJECT_DEMOTED, REJECT_JUNK, REJECT_PROVENANCE, REJECT_QUALITY,
    REJECT_SPECIFICITY, RejectedLesson, rejected_text_hash,
};
pub use lesson_structure::{
    CONTRAST_COSTLY_SHORTCUT, CONTRAST_EXTERNAL_FAILURE, CONTRAST_IN_TURN_RECOVERY,
    CONTRAST_RECURRENCE, LessonEvidence, LessonStructure, parse_when_prefix, render_structured,
};
pub use lesson_utility::{
    LessonOutcomeClass, LessonUtility, SessionVerdictRow, classify_outcome, median_steps,
};
pub use lesson_utility_ops::{LedgerRejectHook, VerdictApplyReport};
pub use lessons::{
    InjectionOutcome, LESSON_ERROR_NEAR_JACCARD, LESSON_PROBATION_MIN_INJECTIONS,
    LESSON_PRUNE_MIN_INJECTIONS, LESSON_RECENCY_HALF_LIFE_SECS, LESSON_RECENCY_WEIGHT,
    LESSON_TTL_SECS, Lesson, LessonProvenance, LessonTrigger, ScopeOptions,
};
pub use lessons_quality::{
    LESSON_DEMOTE_AFTER_UNHELPFUL, LessonQualityVerdict, is_plumbing_key, lesson_is_demoted,
    lesson_rank_tier, validate_lesson_text,
};
pub use lessons_scope::MAX_LESSONS_PER_SCOPE;
pub use rank::{
    FusionMode, RankWeights, RecallQuery, ScoreParts, ScoredEntry, contradiction_decay_factor,
    cosine_similarity, decay_factor, effective_confidence, entity_boost, entity_match_weight,
    entry_entity_links, extract_query_entities, fts_match_query, is_negating_token, normalize_bm25,
    normalize_bm25_sigmoid, normalize_text, passes_tag_filter, recency_score,
    rescore_with_entity_utility, rescore_with_graph, rrf_fuse, score_hit, score_hit_with_vector,
    sigmoid_bm25_params, tag_overlap, text_polarity, texts_contradict, utility_update,
};
pub use scope_seq::{ContradictionRecord, ScopeSeq};
pub use store::retention::{
    DECAY_FLOOR, DECAY_HALF_LIFE_SECS, DECAY_MIN_AGE_SECS, MAX_ENTRIES, MAX_LESSONS,
    MAX_POOL_ENTRIES,
};
pub use store::{DEDUP_BOOST, MemoryStore, REINFORCE_STEP};
pub use subject::{
    is_structure_scope, is_subject_scope, parse_subject_scope, structure_scope_matches,
    subject_named_in_text, subject_probe, subject_scope, subject_scope_matches,
    workspace_probe_subjects, workspace_subjects,
};

pub use playbook::{
    PLAYBOOK_DISTILL_MAX_TOKENS, PLAYBOOK_MAX_CHARS, PLAYBOOK_MAX_ENTRIES, PlaybookEntry,
    curator_cycle, curator_merge, distill_lessons, load_playbook, needs_refine, persist_playbook,
    prune_playbook, record_playbook_outcome, render_playbook, save_playbook_entry,
};
#[cfg(test)]
#[path = "utf8_smoke_tests.rs"]
mod utf8_smoke_tests;
