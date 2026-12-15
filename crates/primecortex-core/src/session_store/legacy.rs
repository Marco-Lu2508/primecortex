//! Legacy `PCSES01` document shapes, kept only for migration.

use super::state::{LedgerEntry, SCHEMA_VERSION, StoredReflection, TurnInjection};
use primecortex_types::{Message, Session, SessionId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSession {
    /// Session row (id/title/state/provider/model/cwd/timestamps/goal).
    pub(crate) session: Session,
    /// Parent link set by `fork` (`None` for roots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<SessionId>,
    /// Full transcript in order (seq 0..n).
    #[serde(default)]
    pub(crate) messages: Vec<Message>,
    /// Persisted holdout arm label (`on`/`holdout`; `None` =
    /// unassigned legacy session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) holdout_arm: Option<String>,
}

/// The entire persisted store state (single JSON document behind the
/// magic header). All collections are additive with serde defaults so
/// older documents load and stamp up to [`SCHEMA_VERSION`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionDbState {
    /// Schema version of this document.
    #[serde(default = "default_schema_version")]
    pub(crate) schema_version: i64,
    /// Sessions keyed by id string.
    #[serde(default)]
    pub(crate) sessions: BTreeMap<String, StoredSession>,
    /// ACP wire-id → session-id index (O(1) lookup).
    #[serde(default)]
    pub(crate) wire_sessions: BTreeMap<String, String>,
    /// Reflection rows in insertion order.
    #[serde(default)]
    pub(crate) reflections: Vec<StoredReflection>,
    /// Next reflection id (autoincrement).
    #[serde(default)]
    pub(crate) next_reflection_id: i64,
    /// Per-turn injection log rows in insertion order.
    #[serde(default)]
    pub(crate) turn_injections: Vec<TurnInjection>,
    /// Next injection seq (autoincrement; 0 = none assigned yet).
    #[serde(default)]
    pub(crate) next_injection_seq: i64,
    /// Tool-effect ledger rows in global seq order.
    #[serde(default)]
    pub(crate) ledger: Vec<LedgerEntry>,
    /// Next ledger seq (autoincrement; 0 = none assigned yet).
    #[serde(default)]
    pub(crate) next_ledger_seq: i64,
}

fn default_schema_version() -> i64 {
    SCHEMA_VERSION
}

impl Default for SessionDbState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            sessions: BTreeMap::new(),
            wire_sessions: BTreeMap::new(),
            reflections: Vec::new(),
            next_reflection_id: 1,
            turn_injections: Vec::new(),
            next_injection_seq: 1,
            ledger: Vec::new(),
            next_ledger_seq: 1,
        }
    }
}

impl SessionDbState {
    /// Normalize autoincrement counters after loading an older
    /// document (absent/zero counters resume past the max stored id).
    pub(crate) fn repair_counters(&mut self) {
        if self.next_reflection_id <= 0
            || self.next_reflection_id <= self.reflections.iter().map(|r| r.id).max().unwrap_or(0)
        {
            self.next_reflection_id = self
                .reflections
                .iter()
                .map(|r| r.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.next_injection_seq <= 0
            || self.next_injection_seq
                <= self
                    .turn_injections
                    .iter()
                    .map(|r| r.seq)
                    .max()
                    .unwrap_or(0)
        {
            self.next_injection_seq = self
                .turn_injections
                .iter()
                .map(|r| r.seq)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.next_ledger_seq <= 0
            || self.next_ledger_seq <= self.ledger.iter().map(|e| e.seq).max().unwrap_or(0)
        {
            self.next_ledger_seq = self
                .ledger
                .iter()
                .map(|e| e.seq)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.schema_version <= 0 {
            self.schema_version = SCHEMA_VERSION;
        }
    }
}
