//! T58 scope-sequence + contradiction store operations.

use super::scope_seq::{ContradictionRecord, ScopeSeq, T_CONTRADICTIONS, T_SCOPE_SEQ};
use crate::store::MemoryStore;
use crate::store::api::{db_err, entry_key, write_tx};
use primecortex_types::{PrimeCortexError, Result};

fn seq_key(scope: &str) -> Vec<u8> {
    entry_key(&format!("scope:{scope}"))
}

impl MemoryStore {
    /// Current sequence for a scope (next unassigned number;
    /// 1 when nothing was ever sequenced).
    pub fn scope_sequence(&self, cwd: &str) -> Result<i64> {
        let scope =
            crate::fingerprint::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
        self.scope_sequence_for_scope(&scope)
    }

    /// Current sequence for a resolved scope string.
    pub fn scope_sequence_for_scope(&self, scope: &str) -> Result<i64> {
        match self
            .db_handle()
            .get(T_SCOPE_SEQ, &seq_key(scope))
            .map_err(db_err)?
        {
            Some(bytes) => {
                let row: ScopeSeq = serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("scope seq decode: {e}")))?;
                Ok(row.next.max(1))
            }
            None => Ok(1),
        }
    }

    /// Allocate the next sequence number for a scope.
    pub fn alloc_scope_seq(&self, scope: &str) -> Result<i64> {
        write_tx(self.db_handle(), |tx| {
            let cur: ScopeSeq = match tx.get(T_SCOPE_SEQ, &seq_key(scope)).map_err(db_err)? {
                Some(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("scope seq decode: {e}")))?,
                None => ScopeSeq { next: 1 },
            };
            let assigned = cur.next.max(1);
            let updated = ScopeSeq {
                next: assigned.saturating_add(1),
            };
            tx.put_json(T_SCOPE_SEQ, &seq_key(scope), &updated)
                .map_err(db_err)?;
            Ok(assigned)
        })
    }

    /// Lazily backfill: assign sequences to unsequenced rows in
    /// timestamp order (old rows read as oldest). Called from
    /// retrieval paths; idempotent once counter passes max.
    pub fn backfill_episode_seqs(&self, scope: &str) -> Result<()> {
        let mut eps = self.episodes_for_scope(scope)?;
        let unseq: Vec<_> = eps
            .iter()
            .filter(|e| e.seq.is_none())
            .map(|e| e.session_id.clone())
            .collect();
        if unseq.is_empty() {
            return Ok(());
        }
        eps.sort_by_key(|e| e.recorded_at);
        for e in eps.iter().filter(|e| e.seq.is_none()) {
            let seq = self.alloc_scope_seq(scope)?;
            let key = entry_key(&format!("{}\u{1}session:{}", scope, e.session_id));
            write_tx(self.db_handle(), |tx| {
                let Some(bytes) = tx.get(crate::episodes::T_EPISODES, &key).map_err(db_err)? else {
                    return Ok(());
                };
                let mut row: crate::episodes::Episode = serde_json::from_slice(&bytes)
                    .map_err(|ex| PrimeCortexError::Storage(format!("episode decode: {ex}")))?;
                if row.seq.is_none() {
                    row.seq = Some(seq);
                    tx.put_json(crate::episodes::T_EPISODES, &key, &row)
                        .map_err(db_err)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Record one contradiction verdict for an item (T58):
    /// appends the verdict's sequence number. Utility counters
    /// are never touched by this keyspace.
    pub fn record_contradiction(&self, item_id: &str, seq: i64) -> Result<()> {
        self.record_contradiction_kind(item_id, seq, true)
    }

    /// Record a re-confirmation (passed verdict rendering the
    /// item after its contradictions).
    pub fn record_reconfirmation(&self, item_id: &str, seq: i64) -> Result<()> {
        self.record_contradiction_kind(item_id, seq, false)
    }

    fn record_contradiction_kind(&self, item_id: &str, seq: i64, contradicted: bool) -> Result<()> {
        write_tx(self.db_handle(), |tx| {
            let mut rec: ContradictionRecord = match tx
                .get(T_CONTRADICTIONS, &entry_key(item_id))
                .map_err(db_err)?
            {
                Some(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("contradiction decode: {e}")))?,
                None => ContradictionRecord {
                    item_id: item_id.to_owned(),
                    contradicted_seqs: Vec::new(),
                    reconfirmed_seqs: Vec::new(),
                },
            };
            if contradicted {
                if !rec.contradicted_seqs.contains(&seq) {
                    rec.contradicted_seqs.push(seq);
                }
            } else if !rec.reconfirmed_seqs.contains(&seq) {
                rec.reconfirmed_seqs.push(seq);
            }
            tx.put_json(T_CONTRADICTIONS, &entry_key(item_id), &rec)
                .map_err(db_err)?;
            Ok(())
        })
    }

    /// Contradiction record of one item (default empty).
    pub fn contradiction_record(&self, item_id: &str) -> Result<ContradictionRecord> {
        match self
            .db_handle()
            .get(T_CONTRADICTIONS, &entry_key(item_id))
            .map_err(db_err)?
        {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("contradiction decode: {e}")))?),
            None => Ok(ContradictionRecord {
                item_id: item_id.to_owned(),
                ..ContradictionRecord::default()
            }),
        }
    }

    /// Whether an item is contradiction-demoted at `current_seq`.
    pub fn item_contradiction_demoted(&self, item_id: &str, current_seq: i64) -> Result<bool> {
        Ok(self.contradiction_record(item_id)?.is_demoted(current_seq))
    }
}
