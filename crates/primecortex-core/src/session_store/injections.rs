//! Per-turn injection log, holdout arm labels and holdout inputs.

use primecortex_db::Key;
use primecortex_types::{ContentPart, PrimeCortexError, Result, Role};

use super::api::{
    SessionStore, T_INJECTIONS, T_META, counters_tx, db_err, meta_key, put_counters_tx,
    read_messages, session_prefix, write_tx,
};
use super::holdout::{HoldoutArm, HoldoutSessionInput, MistakeSignature};
use super::state::{StoredSessionMeta, TurnInjection};

impl SessionStore {
    /// Record one provider call's injection rows in ONE transaction
    /// (all-or-nothing). `seq`/`created_at` on input rows are
    /// ignored — the store assigns them (one timestamp per batch).
    pub fn record_turn_injections(&self, rows: &[TurnInjection]) -> Result<usize> {
        for row in rows {
            for (label, value) in [
                ("session_id", row.session_id.as_str()),
                ("kind", row.kind.as_str()),
                ("item_id", row.item_id.as_str()),
                ("provenance", row.provenance.as_str()),
            ] {
                if value.trim().is_empty() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "record_turn_injections: {label} must not be empty"
                    )));
                }
            }
            if row.turn_index < 0 || row.step < 0 || row.chars < 0 {
                return Err(PrimeCortexError::InvalidInput(
                    "record_turn_injections: turn_index/step/chars must be >= 0".to_owned(),
                ));
            }
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let created_at = chrono::Utc::now().timestamp();
        let batch: Vec<TurnInjection> = rows
            .iter()
            .map(|r| TurnInjection {
                seq: 0,
                session_id: r.session_id.clone(),
                turn_index: r.turn_index,
                step: r.step,
                kind: r.kind.clone(),
                item_id: r.item_id.clone(),
                chars: r.chars,
                provenance: r.provenance.clone(),
                included: r.included,
                created_at,
            })
            .collect();
        let count = batch.len();
        write_tx(&self.db, |tx| {
            let mut counters = counters_tx(tx)?;
            for row in &batch {
                let seq = counters.next_injection_seq.max(1);
                counters.next_injection_seq = seq.saturating_add(1);
                let mut stored = row.clone();
                stored.seq = seq;
                let key = Key::new()
                    .str(&stored.session_id)
                    .u64(u64::try_from(seq).unwrap_or(0))
                    .into_bytes();
                tx.put_json(T_INJECTIONS, &key, &stored).map_err(db_err)?;
            }
            put_counters_tx(tx, &counters)?;
            Ok(())
        })?;
        Ok(count)
    }

    /// All injection-log rows of one session, in insertion order.
    pub fn turn_injections(&self, session_id: &str) -> Result<Vec<TurnInjection>> {
        let rows = self
            .db
            .scan_prefix(T_INJECTIONS, &session_prefix(session_id))
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice::<TurnInjection>(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("turn injection decode: {e}"))
                })?,
            );
        }
        Ok(out)
    }

    /// Persist (or overwrite) the holdout arm of one session row.
    /// Unknown session = no-op returning `false`; `updated_at` is
    /// deliberately NOT refreshed.
    pub fn set_holdout_arm(&self, session_id: &str, arm: HoldoutArm) -> Result<bool> {
        write_tx(&self.db, |tx| {
            let Some(mut meta) = tx
                .get_json::<StoredSessionMeta>(T_META, &meta_key(session_id))
                .map_err(db_err)?
            else {
                return Ok(false);
            };
            meta.holdout_arm = Some(arm.as_str().to_owned());
            tx.put_json(T_META, &meta_key(session_id), &meta)
                .map_err(db_err)?;
            Ok(true)
        })
    }

    /// The persisted holdout arm of one session (`None` = unassigned,
    /// unknown, or an unparseable stored label).
    pub fn holdout_arm(&self, session_id: &str) -> Result<Option<HoldoutArm>> {
        let meta = super::api::read_meta(self.db_handle(), session_id)?;
        Ok(meta
            .and_then(|m| m.holdout_arm)
            .as_deref()
            .and_then(HoldoutArm::parse))
    }

    /// Assemble [`HoldoutSessionInput`]s for every session row
    /// (see the legacy docs on this method: eligible signatures from
    /// lesson injection rows, occurred signatures from error tool
    /// results in later turns than first eligibility).
    pub fn holdout_session_inputs(
        &self,
        lesson_signatures: &std::collections::HashMap<String, MistakeSignature>,
    ) -> Result<Vec<HoldoutSessionInput>> {
        let rows = self.db.scan_prefix(T_META, b"").map_err(db_err)?;
        let mut metas: Vec<StoredSessionMeta> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            metas.push(
                serde_json::from_slice::<StoredSessionMeta>(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("session meta decode: {e}")))?,
            );
        }
        metas.sort_by(|a, b| {
            a.session
                .created_at
                .cmp(&b.session.created_at)
                .then_with(|| a.session.id.to_string().cmp(&b.session.id.to_string()))
        });
        let mut out = Vec::with_capacity(metas.len());
        for meta in &metas {
            let session_id = meta.session.id.to_string();
            let arm = meta.holdout_arm.as_deref().and_then(HoldoutArm::parse);
            let mut eligible: Vec<MistakeSignature> = Vec::new();
            let mut first_eligible_turn: Option<i64> = None;
            for row in self
                .turn_injections(&session_id)?
                .iter()
                .filter(|r| r.kind == "lesson")
            {
                let is_evidence = (row.included
                    && row.provenance == super::state::INJECTION_PROVENANCE_STORE)
                    || row.provenance == super::state::INJECTION_PROVENANCE_STORE_SHADOW;
                if !is_evidence {
                    continue;
                }
                if let Some(sig) = lesson_signatures.get(&row.item_id)
                    && !eligible.contains(sig)
                {
                    eligible.push(sig.clone());
                }
                first_eligible_turn = Some(
                    first_eligible_turn.map_or(row.turn_index, |t: i64| t.min(row.turn_index)),
                );
            }
            let messages = read_messages(&self.db, &session_id)?;
            let threshold = first_eligible_turn.unwrap_or(0);
            let mut occurred: Vec<MistakeSignature> = Vec::new();
            let mut turn_no: i64 = 0;
            for message in &messages {
                if message.role == Role::User {
                    turn_no += 1;
                }
                for part in &message.content {
                    if let ContentPart::ToolResult {
                        content,
                        name,
                        is_error: true,
                        ..
                    } = part
                        && turn_no > threshold
                    {
                        let raw = crate::agent::tool_content_error_text(content);
                        if raw.trim().is_empty() {
                            continue;
                        }
                        let class = primecortex_memory::expel::error_class_from_parts(
                            true,
                            false,
                            false,
                            std::slice::from_ref(&raw),
                        );
                        let sig =
                            MistakeSignature::from_error_parts(class, name.clone(), &raw, None);
                        if !occurred.contains(&sig) {
                            occurred.push(sig);
                        }
                    }
                }
            }
            out.push(HoldoutSessionInput {
                session_id,
                arm,
                eligible_signatures: eligible,
                occurred_signatures: Some(occurred),
            });
        }
        Ok(out)
    }
}
