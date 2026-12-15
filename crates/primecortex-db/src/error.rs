//! Error type for CortexDB.

/// Errors returned by CortexDB operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Underlying I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// On-disk damage outside a torn tail write. `segment` is a file name
    /// (or `"MANIFEST"`), `offset` is the byte offset of the first bad frame.
    #[error("corruption in {segment} at offset {offset}")]
    Corruption {
        /// Segment file name (or `MANIFEST`).
        segment: String,
        /// Byte offset of the damaged frame.
        offset: u64,
    },
    /// Malformed on-disk bytes or an invalid argument value.
    #[error("invalid data: {0}")]
    Codec(String),
    /// A named table does not exist.
    #[error("table not found: {0}")]
    TableNotFound(String),
    /// A named secondary index does not exist on a table.
    #[error("index not found: {0}")]
    IndexNotFound(String),
    /// Table name is empty or reserved.
    #[error("invalid table name: {0}")]
    InvalidTable(String),
    /// JSON codec failure in the typed layer.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Operation not available in this build slice (never faked).
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// Result type alias for CortexDB operations.
pub type Result<T> = std::result::Result<T, Error>;
