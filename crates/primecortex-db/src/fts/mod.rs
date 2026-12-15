//! Full-text search maintainer: tokenizer with diacritic folding and
//! CJK bigrams, an inverted index with tombstoned postings, and BM25
//! (OR/AND) top-k queries. Attached to a table via
//! [`crate::TableDef::with_fts`]; query through
//! `Db::search_text` / `ReadView::search_text`.

pub mod fold;
pub mod index;
pub mod query;
pub mod tokenize;

pub use index::FtsMaintainer;
pub use query::FtsMode;
pub use tokenize::tokenize;

use std::sync::Arc;

/// Extractor producing the searchable text for one stored value.
pub type FtsExtractFn = Arc<dyn Fn(&[u8]) -> String + Send + Sync>;

/// Full-text definition for one table: which text to index.
#[derive(Clone)]
pub struct FtsDef {
    /// Text extractor applied to each stored value.
    pub extract: FtsExtractFn,
}

impl FtsDef {
    /// Define full-text indexing with a text extractor.
    pub fn new(extract: impl Fn(&[u8]) -> String + Send + Sync + 'static) -> Self {
        Self {
            extract: Arc::new(extract),
        }
    }
}
