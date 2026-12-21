//! Persistent idempotency ledger + Dead-Letter Queue (DLQ) for external
//! mutating actions (emails, webhooks, tickets, payments, ERP write-backs).
//!
//! Guarantees that a crash or retry after an action has already started or
//! succeeded never blindly repeats the side effect.

use crate::store_json::{load_json_file, save_json_file_atomic};
use primecortex_types::PrimeCortexError;
use primecortex_types::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name under `<data_dir>` storing the persistent action ledger.
pub const ACTION_LEDGER_FILE_NAME: &str = "action-ledger.json";

/// Lifecycle state of one idempotent external action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ActionState {
    InFlight {
        started_unix: i64,
        lease_until_unix: i64,
    },
    Completed {
        completed_unix: i64,
        summary: String,
    },
    DeadLetter {
        failed_unix: i64,
        error: String,
        attempts: u32,
    },
}

/// One recorded external mutating action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub key: String,
    pub action_kind: String,
    pub state: ActionState,
}

/// Verdict returned by [`ActionLedger::try_reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveVerdict {
    /// Caller holds the exclusive lease and may execute the action.
    Reserved,
    /// Action already completed; return stored summary without re-executing.
    AlreadyCompleted(String),
    /// Another worker currently holds a live lease.
    InFlight,
}

/// Persistent or in-memory idempotency ledger + DLQ.
#[derive(Debug)]
pub struct ActionLedger {
    path: Option<PathBuf>,
    records: Mutex<BTreeMap<String, ActionRecord>>,
}

impl ActionLedger {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            records: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(ACTION_LEDGER_FILE_NAME);
        let mut map = BTreeMap::new();
        if let Some(items) = load_json_file::<Vec<ActionRecord>>(&path)? {
            for item in items {
                map.insert(item.key.clone(), item);
            }
        }
        Ok(Self {
            path: Some(path),
            records: Mutex::new(map),
        })
    }

    fn persist_locked(&self, map: &BTreeMap<String, ActionRecord>) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let list: Vec<&ActionRecord> = map.values().collect();
        save_json_file_atomic(path, &list)
    }

    /// Atomically reserve `key` with a lease of `lease_secs` seconds.
    pub fn try_reserve(
        &self,
        key: impl Into<String>,
        action_kind: impl Into<String>,
        now_unix: i64,
        lease_secs: i64,
    ) -> Result<ReserveVerdict> {
        let key = key.into();
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            match &existing.state {
                ActionState::Completed { summary, .. } => {
                    return Ok(ReserveVerdict::AlreadyCompleted(summary.clone()));
                }
                ActionState::InFlight {
                    lease_until_unix, ..
                } if *lease_until_unix > now_unix => {
                    return Ok(ReserveVerdict::InFlight);
                }
                ActionState::DeadLetter { .. } | ActionState::InFlight { .. } => {}
            }
        }
        guard.insert(
            key.clone(),
            ActionRecord {
                key,
                action_kind: action_kind.into(),
                state: ActionState::InFlight {
                    started_unix: now_unix,
                    lease_until_unix: now_unix + lease_secs.max(1),
                },
            },
        );
        self.persist_locked(&guard)?;
        Ok(ReserveVerdict::Reserved)
    }

    pub fn mark_completed(
        &self,
        key: &str,
        summary: impl Into<String>,
        now_unix: i64,
    ) -> Result<()> {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = guard.get_mut(key) else {
            return Err(PrimeCortexError::InvalidInput(format!(
                "action_ledger: unknown key `{key}`"
            )));
        };
        if matches!(rec.state, ActionState::Completed { .. }) {
            return Ok(());
        }
        rec.state = ActionState::Completed {
            completed_unix: now_unix,
            summary: summary.into(),
        };
        self.persist_locked(&guard)
    }

    /// Move a failed action into the Dead-Letter Queue (incrementing attempts).
    pub fn mark_failed_to_dlq(
        &self,
        key: &str,
        error: impl Into<String>,
        now_unix: i64,
    ) -> Result<()> {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = guard.get_mut(key) else {
            return Err(PrimeCortexError::InvalidInput(format!(
                "action_ledger: unknown key `{key}`"
            )));
        };
        if matches!(rec.state, ActionState::Completed { .. }) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "action_ledger: cannot move completed action `{key}` to DLQ"
            )));
        }
        let prev_attempts = match &rec.state {
            ActionState::DeadLetter { attempts, .. } => *attempts,
            _ => 0,
        };
        rec.state = ActionState::DeadLetter {
            failed_unix: now_unix,
            error: error.into(),
            attempts: prev_attempts.saturating_add(1),
        };
        self.persist_locked(&guard)
    }

    #[must_use]
    pub fn dead_letters(&self) -> Vec<ActionRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|r| matches!(r.state, ActionState::DeadLetter { .. }))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prevents_duplicates_tracks_dead_letters_and_persists() {
        let dir = std::env::temp_dir().join(format!("pc-action-ledger-{}", uuid::Uuid::new_v4()));
        let ledger = ActionLedger::open(&dir).expect("open");

        assert_eq!(
            ledger
                .try_reserve("mail-42", "email.send", 100, 60)
                .expect("reserve"),
            ReserveVerdict::Reserved
        );
        assert_eq!(
            ledger
                .try_reserve("mail-42", "email.send", 110, 60)
                .expect("in flight"),
            ReserveVerdict::InFlight
        );
        ledger
            .mark_completed("mail-42", "sent:msg-9", 120)
            .expect("complete");

        let reloaded = ActionLedger::open(&dir).expect("reopen");
        assert_eq!(
            reloaded
                .try_reserve("mail-42", "email.send", 500, 60)
                .expect("replay"),
            ReserveVerdict::AlreadyCompleted("sent:msg-9".into())
        );

        // Failed action moves into DLQ and can be retried once resolved.
        assert_eq!(
            reloaded
                .try_reserve("hook-7", "webhook.post", 200, 30)
                .expect("hook"),
            ReserveVerdict::Reserved
        );
        reloaded
            .mark_failed_to_dlq("hook-7", "HTTP 502", 205)
            .expect("dlq");
        let dlq = reloaded.dead_letters();
        assert_eq!(dlq.len(), 1);
        assert_eq!(dlq[0].key, "hook-7");
        assert_eq!(
            reloaded
                .try_reserve("hook-7", "webhook.post", 300, 30)
                .expect("retry"),
            ReserveVerdict::Reserved
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
