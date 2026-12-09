//! Durable memory: SQLite store (FTS5 + hybrid recall).
//!
//! Phase 1 ships the store contract and FTS5 text recall; the knowledge
//! graph and vector ranking layer on top in later waves. Everything is
//! local-first: one SQLite file, no server, no network.

pub mod store;

pub use store::MemoryStore;
