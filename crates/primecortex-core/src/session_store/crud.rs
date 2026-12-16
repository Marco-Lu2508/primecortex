//! Session CRUD: save/load/list, wire index, fork, goal, delete.

use primecortex_types::{Message, PrimeCortexError, Result, Session, SessionId, SessionState};

use super::api::{
    SessionStore, T_INJECTIONS, T_MESSAGES, T_META, T_REFLECTIONS, T_WIRE, db_err, message_key,
    meta_key, session_prefix, write_tx,
};
use super::media_policy::{MediaPolicy, strip_media_for_storage};
use super::state::StoredSessionMeta;

impl SessionStore {
    /// Insert or replace one session row and its full transcript in
    /// ONE transaction (meta + changed message rows + deletes past
    /// the new end; unchanged message rows are not re-put —
    /// E3/E17 delta save). `updated_at` is refreshed to now unless
    /// already newer.
    pub fn save(&self, session: &Session, messages: &[Message]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let updated = session.updated_at.max(now);
        self.save_inner(session, messages, None, updated)
    }

    fn save_inner(
        &self,
        session: &Session,
        messages: &[Message],
        parent: Option<SessionId>,
        updated_at: i64,
    ) -> Result<()> {
        // E19: under MediaPolicy::Strip the stored transcript carries
        // placeholders instead of media bytes (see the media_policy
        // module docs for the consequences on resume/fork and
        // search). Only the stored copy changes — the caller's
        // in-memory history is never mutated, so repeated saves of
        // the same history store identical bytes.
        let stripped: Vec<Message>;
        let messages: &[Message] = if self.media_policy == MediaPolicy::Strip {
            stripped = strip_media_for_storage(messages);
            &stripped
        } else {
            messages
        };
        // Serialize before opening the transaction so a failure here
        // cannot tear the stored transcript.
        let payloads: Vec<Vec<u8>> = messages
            .iter()
            .map(serde_json::to_vec)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let id = session.id.to_string();
        let mut row = session.clone();
        row.updated_at = updated_at;
        write_tx(&self.db, |tx| {
            let existing: Option<StoredSessionMeta> =
                tx.get_json(T_META, &meta_key(&id)).map_err(db_err)?;
            let existing_parent = parent.or_else(|| existing.as_ref().and_then(|m| m.parent_id));
            let existing_holdout = existing.as_ref().and_then(|m| m.holdout_arm.clone());
            let meta = StoredSessionMeta {
                session: row.clone(),
                parent_id: existing_parent,
                holdout_arm: existing_holdout,
            };
            tx.put_json(T_META, &meta_key(&id), &meta).map_err(db_err)?;
            let prefix = session_prefix(&id);
            let old_count = tx.count_prefix(T_MESSAGES, &prefix).map_err(db_err)?;
            // E3/E17 delta save: still ONE transaction (meta +
            // changed message rows + tail deletes commit or roll
            // back together), but only rows whose stored bytes
            // differ are re-put. Positional byte comparison makes
            // reorders/edits just the changed positions; rows past
            // the new end are deleted below. A crash during the
            // frame write therefore still leaves exactly the old
            // or the new transcript, never a mixture.
            for (seq, payload) in payloads.iter().enumerate() {
                let seq = u64::try_from(seq).unwrap_or(u64::MAX);
                let key = message_key(&id, seq);
                let current = tx.get(T_MESSAGES, &key).map_err(db_err)?;
                if current.as_deref() != Some(payload.as_slice()) {
                    tx.put(T_MESSAGES, &key, payload).map_err(db_err)?;
                }
            }
            for seq in payloads.len()..old_count {
                let seq = u64::try_from(seq).unwrap_or(u64::MAX);
                tx.delete(T_MESSAGES, &message_key(&id, seq))
                    .map_err(db_err)?;
            }
            Ok(())
        })
    }

    /// Load one session + transcript. `NotFound` when unknown.
    pub fn load(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        self.load_by_str(&id.to_string())
    }

    /// Resume = load (exists for call-site clarity).
    pub fn resume(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        self.load(id)
    }

    fn list_metas(&self) -> Result<Vec<StoredSessionMeta>> {
        let rows = self.db.scan_prefix(T_META, b"").map_err(db_err)?;
        let mut metas = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            metas.push(
                serde_json::from_slice::<StoredSessionMeta>(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("session meta decode: {e}")))?,
            );
        }
        // Exact legacy order: updated_at desc, created_at desc
        // (stable sort over key order, as the old BTreeMap scan).
        metas.sort_by(|a, b| {
            b.session
                .updated_at
                .cmp(&a.session.updated_at)
                .then_with(|| b.session.created_at.cmp(&a.session.created_at))
        });
        Ok(metas)
    }

    /// List sessions, newest activity first.
    pub fn list(&self) -> Result<Vec<Session>> {
        Ok(self.list_metas()?.into_iter().map(|m| m.session).collect())
    }

    /// List sessions with their parent link, newest activity first.
    pub fn list_with_parent(&self) -> Result<Vec<(Session, Option<SessionId>)>> {
        Ok(self
            .list_metas()?
            .into_iter()
            .map(|m| (m.session, m.parent_id))
            .collect())
    }

    /// Indexed lookup of the stored session for an ACP wire id.
    pub fn find_by_wire_id(&self, wire_id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        let Some(bytes) = self.db.get(T_WIRE, wire_id.as_bytes()).map_err(db_err)? else {
            return Ok(None);
        };
        let sid = String::from_utf8(bytes).map_err(|_| {
            PrimeCortexError::Storage("corrupt wire_sessions.session_id".to_owned())
        })?;
        Ok(Some(self.load_by_str(&sid)?))
    }

    /// Record (or re-point) the wire-id -> session mapping.
    pub fn set_wire_id(&self, wire_id: &str, session_id: SessionId) -> Result<()> {
        self.db
            .put(
                T_WIRE,
                wire_id.as_bytes(),
                session_id.to_string().as_bytes(),
            )
            .map_err(db_err)
    }

    /// Ensure a persisted (possibly empty) session row exists for
    /// `wire_id` in ONE transaction (meta + wire mapping; an
    /// existing transcript for the template id is replaced, exactly
    /// as the old save-then-map sequence did).
    pub fn ensure_wire_session(&self, wire_id: &str, template: &Session) -> Result<Session> {
        if let Some((session, _)) = self.find_by_wire_id(wire_id)? {
            return Ok(session);
        }
        if wire_id.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "wire_id must not be empty".to_owned(),
            ));
        }
        let mut session = template.clone();
        session.title = Some(format!("acp:{wire_id}\u{1f}"));
        let now = chrono::Utc::now().timestamp();
        session.updated_at = session.updated_at.max(now);
        let id = session.id.to_string();
        let wire = wire_id.to_owned();
        write_tx(&self.db, |tx| {
            let existing: Option<StoredSessionMeta> =
                tx.get_json(T_META, &meta_key(&id)).map_err(db_err)?;
            let meta = StoredSessionMeta {
                session: session.clone(),
                parent_id: existing.as_ref().and_then(|m| m.parent_id),
                holdout_arm: existing.as_ref().and_then(|m| m.holdout_arm.clone()),
            };
            tx.put_json(T_META, &meta_key(&id), &meta).map_err(db_err)?;
            tx.delete_prefix(T_MESSAGES, &session_prefix(&id))
                .map_err(db_err)?;
            tx.put(T_WIRE, wire.as_bytes(), id.as_bytes())
                .map_err(db_err)?;
            Ok(())
        })?;
        Ok(session)
    }

    /// Fork: new session copying the parent's transcript up to (and
    /// including) `up_to` (`None` = all). Parent untouched.
    pub fn fork(&self, source: SessionId, up_to: Option<usize>) -> Result<(Session, Vec<Message>)> {
        let (mut parent, transcript) = self.load(source)?;
        let keep = up_to.map_or(transcript.len(), |n| {
            n.saturating_add(1).min(transcript.len())
        });
        let copied: Vec<Message> = transcript.into_iter().take(keep).collect();
        let now = chrono::Utc::now().timestamp();
        let child = Session {
            id: uuid::Uuid::new_v4(),
            title: parent.title.take().map(|t| format!("{t} (fork)")),
            state: SessionState::Idle,
            provider: parent.provider.clone(),
            model: parent.model.clone(),
            cwd: parent.cwd.clone(),
            created_at: now,
            updated_at: now,
            goal: parent.goal.clone(),
        };
        self.save_inner(&child, &copied, Some(source), child.updated_at)?;
        Ok((child, copied))
    }

    /// Set (or replace) the durable autonomy goal. `None`/empty clears.
    pub fn set_goal(&self, id: SessionId, goal: Option<String>) -> Result<Session> {
        let goal = goal.filter(|g| !g.trim().is_empty());
        let now = chrono::Utc::now().timestamp();
        let sid = id.to_string();
        write_tx(&self.db, |tx| {
            let mut meta: StoredSessionMeta = tx
                .get_json(T_META, &meta_key(&sid))
                .map_err(db_err)?
                .ok_or_else(|| PrimeCortexError::NotFound(format!("session {id}")))?;
            meta.session.goal = goal.clone();
            meta.session.updated_at = now;
            tx.put_json(T_META, &meta_key(&sid), &meta)
                .map_err(db_err)?;
            Ok(())
        })?;
        let (session, _) = self.load(id)?;
        Ok(session)
    }

    /// Read the durable goal of a session (`Ok(None)` = no goal set).
    pub fn goal_of(&self, id: SessionId) -> Result<Option<String>> {
        let (session, _) = self.load(id)?;
        Ok(session.goal)
    }

    /// Delete a session and its meta, messages, injections,
    /// reflections and wire mapping in ONE transaction. Ledger rows
    /// are retained for audit (see module docs). `NotFound` when
    /// unknown. Checkpoint files are the caller's concern.
    pub fn delete(&self, id: SessionId) -> Result<()> {
        let sid = id.to_string();
        write_tx(&self.db, |tx| {
            let exists: Option<StoredSessionMeta> =
                tx.get_json(T_META, &meta_key(&sid)).map_err(db_err)?;
            if exists.is_none() {
                return Err(PrimeCortexError::NotFound(format!("session {id}")));
            }
            let wires = tx.scan_prefix(T_WIRE, b"").map_err(db_err)?;
            for (key, value) in wires {
                if value == sid.as_bytes() {
                    tx.delete(T_WIRE, &key).map_err(db_err)?;
                }
            }
            tx.delete_prefix(T_MESSAGES, &session_prefix(&sid))
                .map_err(db_err)?;
            tx.delete_prefix(T_INJECTIONS, &session_prefix(&sid))
                .map_err(db_err)?;
            // LEARN-13: session-indexed (only this session's rows
            // are decoded), not a whole-table scan.
            let reflections = tx
                .index_scan(T_REFLECTIONS, "session", sid.as_bytes())
                .map_err(db_err)?;
            for (key, bytes) in reflections {
                let row: super::state::StoredReflection = serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("reflection decode: {e}")))?;
                if row.session_id == sid {
                    tx.delete(T_REFLECTIONS, &key).map_err(db_err)?;
                }
            }
            tx.delete(T_META, &meta_key(&sid)).map_err(db_err)?;
            Ok(())
        })
    }
}
