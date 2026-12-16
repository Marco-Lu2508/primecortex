//! CortexDB (`primecortex-db`): pure-Rust log-structured embedded database.
//!
//! Segments of CRC-checked transaction frames, in-memory ordered indexes,
//! multi-process safety via a file lock, group commit, and a typed JSON
//! table layer over raw byte tables.

pub mod cache;
pub mod codec;
pub mod compaction;
pub mod db;
pub mod error;
pub mod fts;
pub mod hint;
pub mod key;
pub mod lock;
pub mod maintainer;
pub mod manifest;
pub mod options;
pub mod point_index;
pub mod point_plan;
pub mod prealloc;
pub mod recovery;
pub mod segment;
pub mod snapshot;
pub mod state;
pub mod state_apply;
pub mod table;
pub mod vector;

pub use db::verify::{VerifyCorruption, VerifyReport};
pub use db::{Db, Stats};
pub use error::{Error, Result};
pub use fts::{FtsDef, FtsMode, MAX_TERM_PREFIX_EXPANSIONS};
pub use key::{Key, KeyReader};
pub use maintainer::{IndexDef, Maintainer, TableDef};
pub use options::{Durability, IoHook, Options};
pub use table::Table;
pub use vector::VectorDef;
