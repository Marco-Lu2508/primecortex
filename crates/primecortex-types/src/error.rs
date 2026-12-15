//! Error taxonomy shared by all PrimeCortex crates.

use serde::{Deserialize, Serialize};

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, PrimeCortexError>;

/// Every failure PrimeCortex surfaces, in one enum.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PrimeCortexError {
    /// Caller/input problem (bad config, invalid arguments).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A referenced entity does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The operation is recognized but intentionally not implemented.
    /// Callers hide the corresponding control instead of faking support.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Provider/model failure (network, quota, provider 5xx, ...).
    #[error("provider error: {0}")]
    Provider(String),
    /// Provider/model failure with an HTTP status code when the provider
    /// reported one (`None` for transport-level failures). Carrying the
    /// status lets the retry layer distinguish retryable 429/5xx from
    /// terminal 4xx without string matching.
    #[error("provider error (status {status:?}): {message}")]
    ProviderDetailed {
        /// HTTP status code, when known.
        status: Option<u16>,
        /// Human-readable detail (body excerpt; never credentials).
        message: String,
    },
    /// Tool execution failure.
    #[error("tool error: {0}")]
    Tool(String),
    /// Persistence failure (SQLite, filesystem).
    #[error("storage error: {0}")]
    Storage(String),
    /// Permission denied / approval required but not granted.
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// Serialization boundary failure.
    #[error("serialization: {0}")]
    Serialization(String),
}

impl serde::Serialize for PrimeCortexError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Repr<'a> {
            kind: &'static str,
            message: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            status: Option<u16>,
        }
        let (kind, message, status) = match self {
            Self::InvalidInput(m) => ("invalid_input", m.as_str(), None),
            Self::NotFound(m) => ("not_found", m.as_str(), None),
            Self::Unsupported(m) => ("unsupported", m.as_str(), None),
            Self::Provider(m) => ("provider", m.as_str(), None),
            Self::ProviderDetailed { status, message } => ("provider", message.as_str(), *status),
            Self::Tool(m) => ("tool", m.as_str(), None),
            Self::Storage(m) => ("storage", m.as_str(), None),
            Self::PermissionDenied(m) => ("permission_denied", m.as_str(), None),
            Self::Serialization(m) => ("serialization", m.as_str(), None),
        };
        Repr {
            kind,
            message,
            status,
        }
        .serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for PrimeCortexError {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Repr {
            kind: String,
            message: String,
            #[serde(default)]
            status: Option<u16>,
        }
        let r = Repr::deserialize(d)?;
        // Provider errors carrying a status round-trip as ProviderDetailed;
        // without one they stay plain Provider (old payloads still parse).
        if r.kind == "provider" && r.status.is_some() {
            return Ok(Self::ProviderDetailed {
                status: r.status,
                message: r.message,
            });
        }
        Ok(match r.kind.as_str() {
            "invalid_input" => Self::InvalidInput(r.message),
            "not_found" => Self::NotFound(r.message),
            "unsupported" => Self::Unsupported(r.message),
            "provider" => Self::Provider(r.message),
            "tool" => Self::Tool(r.message),
            "storage" => Self::Storage(r.message),
            "permission_denied" => Self::PermissionDenied(r.message),
            _ => Self::Serialization(r.message),
        })
    }
}

impl From<serde_json::Error> for PrimeCortexError {
    fn from(e: serde_json::Error) -> Self {
        Self::Serialization(e.to_string())
    }
}

impl From<std::io::Error> for PrimeCortexError {
    fn from(e: std::io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}
