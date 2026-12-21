//! RFC 6238 TOTP (2FA, HMAC-SHA256) & revocable per-agent cryptographic identity registry (#33).
//!
//! Pure Rust, zero new dependencies (uses existing `hmac` + `sha2` crates).

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;

type HmacSha256 = Hmac<Sha256>;

/// Compute a 6-digit RFC 6238 TOTP code (HMAC-SHA256) for `unix_secs` with 30s time step.
#[must_use]
pub fn totp_code(secret: &[u8], unix_secs: u64) -> Option<u32> {
    let counter = unix_secs / 30;
    let mut mac = HmacSha256::new_from_slice(secret).ok()?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[31] & 0x0f);
    let bin = ((u32::from(digest[offset] & 0x7f)) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    Some(bin % 1_000_000)
}

/// Verify a 6-digit TOTP code allowing ±1 time-step skew (constant-time compare).
#[must_use]
pub fn verify_totp(secret: &[u8], unix_secs: u64, candidate: u32) -> bool {
    if candidate > 999_999 {
        return false;
    }
    let cand_s = format!("{candidate:06}");
    let mut matched = false;
    for delta in [-30i64, 0, 30] {
        let shifted = if delta < 0 {
            unix_secs.saturating_sub((-delta) as u64)
        } else {
            unix_secs.saturating_add(delta as u64)
        };
        if let Some(code) = totp_code(secret, shifted) {
            let expected_s = format!("{code:06}");
            let mut diff = 0u8;
            for (a, b) in expected_s.bytes().zip(cand_s.bytes()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                matched = true;
            }
        }
    }
    matched
}

/// Distinct identity kind separating human, solo agent, and delegated agent actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityKind {
    Human { user_id: String },
    AgentSolo { agent_id: String },
    AgentOnBehalfOf { agent_id: String, user_id: String },
}

/// One issued, revocable identity record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdentityRecord {
    pub id: String,
    pub identity: IdentityKind,
    pub revoked: bool,
}

/// In-memory revocable registry of human/agent identities (no restart needed).
#[derive(Debug, Default)]
pub struct IdentityRegistry {
    records: BTreeMap<String, AgentIdentityRecord>,
}

impl IdentityRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issue(&mut self, id: impl Into<String>, identity: IdentityKind) {
        let id = id.into();
        self.records.insert(
            id.clone(),
            AgentIdentityRecord {
                id,
                identity,
                revoked: false,
            },
        );
    }

    pub fn revoke(&mut self, id: &str) -> bool {
        if let Some(rec) = self.records.get_mut(id) {
            rec.revoked = true;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn active(&self, id: &str) -> Option<&AgentIdentityRecord> {
        self.records.get(id).filter(|r| !r.revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totp_verifies_window_and_rejects_wrong_code() {
        let secret = b"12345678901234567890";
        let code = totp_code(secret, 1_700_000_000).expect("totp");
        assert!(verify_totp(secret, 1_700_000_000, code));
        assert!(verify_totp(secret, 1_700_000_029, code));
        assert!(!verify_totp(secret, 1_700_000_000, (code + 1) % 1_000_000));
    }

    #[test]
    fn agent_identity_revokes_immediately() {
        let mut reg = IdentityRegistry::new();
        reg.issue(
            "tok-1",
            IdentityKind::AgentOnBehalfOf {
                agent_id: "ops".into(),
                user_id: "u1".into(),
            },
        );
        assert!(reg.active("tok-1").is_some());
        assert!(reg.revoke("tok-1"));
        assert!(reg.active("tok-1").is_none());
    }
}
