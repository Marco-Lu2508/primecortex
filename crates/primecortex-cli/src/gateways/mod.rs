//! Shared multi-platform chat gateway plumbing (`discord`, `slack`, `whatsapp`).
//!
//! Every gateway enforces an explicit allowlist, isolates one [`Session`] +
//! message history per channel/sender key, and delegates turns through
//! [`GatewayDriver`] so tests can drive everything with fake loopback servers.

pub mod discord;
pub mod nextcloud_talk;
pub mod slack;
pub mod whatsapp;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use primecortex_core::Agent;
use primecortex_tools::ToolContext;
use primecortex_types::{Message, Session};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

type HmacSha256 = Hmac<Sha256>;

/// One turn driver shared by Discord, Slack, and WhatsApp gateways.
#[async_trait]
pub trait GatewayDriver: Send + Sync {
    /// Run a single user prompt inside `channel_key`'s session and return the assistant reply.
    async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String>;

    /// Reset/drop `channel_key`'s conversation history (`/new` or `/reset`).
    async fn reset_session(&self, channel_key: &str);
}

struct Slot {
    session: Session,
    history: Vec<Message>,
}

/// Production [`GatewayDriver`] backed by [`primecortex_core::Agent`].
pub struct AgentGatewayDriver {
    build_agent: Box<dyn Fn(Session) -> Agent + Send + Sync>,
    new_session: Box<dyn Fn() -> Session + Send + Sync>,
    cwd: String,
    slots: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
}

impl AgentGatewayDriver {
    /// Build a driver from closures constructing fresh sessions and agents.
    pub fn new(
        build_agent: impl Fn(Session) -> Agent + Send + Sync + 'static,
        new_session: impl Fn() -> Session + Send + Sync + 'static,
        cwd: impl Into<String>,
    ) -> Self {
        Self {
            build_agent: Box::new(build_agent),
            new_session: Box::new(new_session),
            cwd: cwd.into(),
            slots: Mutex::new(HashMap::new()),
        }
    }

    async fn slot(&self, key: &str) -> Arc<Mutex<Slot>> {
        let mut map = self.slots.lock().await;
        map.entry(key.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Slot {
                    session: (self.new_session)(),
                    history: Vec::new(),
                }))
            })
            .clone()
    }
}

#[async_trait]
impl GatewayDriver for AgentGatewayDriver {
    async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String> {
        let slot = self.slot(channel_key).await;
        let mut guard = slot.lock().await;
        let agent = (self.build_agent)(guard.session.clone());
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: guard.session.id.to_string(),
        };
        let mut history = std::mem::take(&mut guard.history);
        let outcome = agent.run_turn(&mut history, prompt.to_owned(), &ctx).await;
        guard.history = history;
        match outcome {
            Ok(out) => {
                if out.text.trim().is_empty() {
                    Ok("(done; no text response)".to_owned())
                } else {
                    Ok(out.text)
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    async fn reset_session(&self, channel_key: &str) {
        self.slots.lock().await.remove(channel_key);
    }
}

/// Parse a comma-separated allowlist env var (`*` allows all, empty fails closed).
pub fn parse_allowlist(raw: Option<&str>) -> Result<Allowlist, String> {
    let val = raw.map(str::trim).unwrap_or("");
    if val.is_empty() {
        return Err(
            "allowlist env var is unset or empty (fail-closed; set '*' or comma-separated IDs)"
                .into(),
        );
    }
    if val == "*" {
        return Ok(Allowlist::Wildcard);
    }
    let set: HashSet<String> = val
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if set.is_empty() {
        return Err("allowlist contained no valid IDs".into());
    }
    Ok(Allowlist::Exact(set))
}

/// Channel/sender authorization rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowlist {
    /// Explicit `*` opt-in.
    Wildcard,
    /// Exact ID set.
    Exact(HashSet<String>),
}

impl Allowlist {
    /// Whether `id` is authorized.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Exact(set) => set.contains(id),
        }
    }
}

/// Split `text` into platform-bounded chunks without breaking UTF-8 boundaries.
#[must_use]
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(64);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec!["(empty response)".to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        if rest.chars().count() <= limit {
            chunks.push(rest.to_owned());
            break;
        }
        let mut split_byte = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(b, _)| b);
        if let Some(nl) = rest[..split_byte].rfind('\n')
            && nl > split_byte / 2
        {
            split_byte = nl + 1;
        }
        chunks.push(rest[..split_byte].trim_end().to_owned());
        rest = rest[split_byte..].trim_start();
    }
    chunks
}

/// Constant-time-ish lowercase hex comparison for HMAC-SHA256 verification.
#[must_use]
pub fn verify_hmac_sha256_hex(secret: &str, message: &[u8], expected_hex: &str) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(message);
    let actual: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual.len() != expected.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in actual.bytes().zip(expected.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_fails_closed_when_empty_and_supports_wildcard_or_ids() {
        assert!(parse_allowlist(None).is_err());
        assert!(parse_allowlist(Some("  ")).is_err());
        assert!(parse_allowlist(Some("*")).unwrap().contains("123"));
        let exact = parse_allowlist(Some("ch1, ch2")).unwrap();
        assert!(exact.contains("ch1"));
        assert!(!exact.contains("ch3"));
    }

    #[test]
    fn chunk_text_splits_cleanly() {
        let long = "a\n".repeat(120);
        let chunks = chunk_text(&long, 80);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 80));
    }

    #[test]
    fn hmac_sha256_hex_verifies_valid_and_rejects_tampered() {
        let mut mac = HmacSha256::new_from_slice(b"s3cr3t").unwrap();
        mac.update(b"payload");
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify_hmac_sha256_hex("s3cr3t", b"payload", &sig));
        assert!(!verify_hmac_sha256_hex("s3cr3t", b"tampered", &sig));
    }
}
