//! Pure-Rust memory store on CortexDB: hybrid recall (BM25 text
//! relevance + recency + confidence, optionally embedding cosine),
//! dedup-on-upsert, decay, tag filtering and knowledge-graph edges.
//!
//! Tables: `entries` (FTS on entry text; `dedup` and `tag`
//! indexes), `relations` (`target`/`relation` indexes),
//! `entity_links` (`entry` index), `lessons`, `counters`.
//! Embeddings stay JSON floats on the entry and cosine runs over
//! the bounded candidate set in `rank.rs` (engine `VectorDef` is
//! per-dims and entries have mixed dims — not forced to one dims).
//! Every public method is one CortexDB transaction; there is no
//! whole-state clone and no file-stamp freshness dance — the db
//! lock + catch-up provide cross-process coherence.

pub mod api;
pub mod heal;
pub mod migrate;
pub mod ops;
pub mod queries;
pub mod recall;
pub mod recall_graph;
pub mod state;
pub mod upsert;

pub use api::MemoryStore;
pub use state::{DEDUP_BOOST, REINFORCE_STEP};

pub(crate) use state::{MemoryDbState, StoredEntityLink, StoredMemoryEntry, StoredRelation};

#[cfg(test)]
mod tests;
