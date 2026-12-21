//! Tamper-evident SHA-256 hash-chained audit records (pure Rust, zero new deps).
//!
//! Each entry hashes `prev_hash | seq | at_unix | actor | action | target | outcome`.
//! Editing, reordering, inserting, or deleting any record breaks verification.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Initial `prev_hash` for sequence number 0.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// One hash-chained audit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditChainEntry {
    pub seq: u64,
    pub at_unix: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub outcome: String,
    pub prev_hash: String,
    pub hash: String,
}

fn hex_sha256(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn compute_hash(
    prev_hash: &str,
    seq: u64,
    at_unix: i64,
    actor: &str,
    action: &str,
    target: &str,
    outcome: &str,
) -> String {
    // Length-prefix variable fields so delimiter collisions cannot forge hashes.
    let canonical = format!(
        "{prev_hash}|{seq}|{at_unix}|{}|{actor}|{}|{action}|{}|{target}|{}|{outcome}",
        actor.len(),
        action.len(),
        target.len(),
        outcome.len()
    );
    hex_sha256(&canonical)
}

/// Append-only tamper-evident audit chain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditChain {
    entries: Vec<AuditChainEntry>,
}

impl AuditChain {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Append a new record chained to the previous entry's hash.
    pub fn append(
        &mut self,
        at_unix: i64,
        actor: impl Into<String>,
        action: impl Into<String>,
        target: impl Into<String>,
        outcome: impl Into<String>,
    ) -> &AuditChainEntry {
        let seq = self.entries.len() as u64;
        let prev_hash = self
            .entries
            .last()
            .map_or_else(|| GENESIS_HASH.to_owned(), |e| e.hash.clone());
        let actor = actor.into();
        let action = action.into();
        let target = target.into();
        let outcome = outcome.into();
        let hash = compute_hash(&prev_hash, seq, at_unix, &actor, &action, &target, &outcome);
        self.entries.push(AuditChainEntry {
            seq,
            at_unix,
            actor,
            action,
            target,
            outcome,
            prev_hash,
            hash,
        });
        &self.entries[seq as usize]
    }

    #[must_use]
    pub fn entries(&self) -> &[AuditChainEntry] {
        &self.entries
    }

    /// Verify chain continuity and every record's SHA-256 digest.
    /// Returns `Err(seq)` pointing at the first broken entry.
    pub fn verify(&self) -> Result<(), u64> {
        let mut expected_prev = GENESIS_HASH;
        for (idx, e) in self.entries.iter().enumerate() {
            let expected_seq = idx as u64;
            if e.seq != expected_seq || e.prev_hash != expected_prev {
                return Err(e.seq);
            }
            let recomputed = compute_hash(
                &e.prev_hash,
                e.seq,
                e.at_unix,
                &e.actor,
                &e.action,
                &e.target,
                &e.outcome,
            );
            if e.hash != recomputed {
                return Err(e.seq);
            }
            expected_prev = &e.hash;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tampering_deletion_and_reordering() {
        let mut chain = AuditChain::new();
        chain.append(100, "agent:ops", "email.send", "thread-1", "approved");
        chain.append(105, "agent:qa", "test.run", "repo-a", "passed");
        chain.append(110, "human:owner", "loop.dismiss", "loop-9", "ok");
        assert_eq!(chain.verify(), Ok(()));

        let mut tampered = chain.clone();
        tampered.entries[1].outcome = "failed".to_owned();
        assert_eq!(tampered.verify(), Err(1));

        let mut deleted = chain.clone();
        deleted.entries.remove(0);
        assert!(deleted.verify().is_err());

        let mut swapped = chain;
        swapped.entries.swap(1, 2);
        assert!(swapped.verify().is_err());
    }
}
