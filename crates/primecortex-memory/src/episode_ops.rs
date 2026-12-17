//! T57 episode store operations: scoped put/list with
//! retention (oldest passed evicted first), idempotent per
//! (session, scope).

use super::episodes::{EPISODE_RETENTION_DEFAULT, Episode, EpisodeOutcome, T_EPISODES};
use crate::store::MemoryStore;
use crate::store::api::{db_err, entry_key, write_tx};
use primecortex_types::{PrimeCortexError, Result};

fn episode_key(scope: &str, session_id: &str) -> Vec<u8> {
    entry_key(&format!("{scope}\u{1}session:{session_id}"))
}

impl MemoryStore {
    /// Store one episode (idempotent per session+scope).
    /// Returns the storage key id (`<scope>␟session:<id>`).
    /// Retention: over `EPISODE_RETENTION_DEFAULT` rows in the
    /// scope, evict oldest passed first, else oldest overall.
    pub fn put_episode(&self, episode: &Episode) -> Result<String> {
        let key_id = format!(
            "{}\u{1}session:{}",
            episode.workspace_scope, episode.session_id
        );
        // T58: assign a sequence number only on first write
        // (idempotent re-stores never advance the counter).
        let key0 = episode_key(&episode.workspace_scope, &episode.session_id);
        let exists = self
            .db_handle()
            .get(T_EPISODES, &key0)
            .map_err(db_err)?
            .is_some();
        let mut episode_owned;
        let episode: &Episode = if episode.seq.is_none() && !exists {
            let seq = self.alloc_scope_seq(&episode.workspace_scope)?;
            episode_owned = episode.clone();
            episode_owned.seq = Some(seq);
            &episode_owned
        } else {
            episode
        };
        write_tx(self.db_handle(), |tx| {
            let key = episode_key(&episode.workspace_scope, &episode.session_id);
            if tx.get(T_EPISODES, &key).map_err(db_err)?.is_some() {
                return Ok(key_id);
            }
            tx.put_json(T_EPISODES, &key, episode).map_err(db_err)?;
            // Retention within this transaction.
            let prefix = format!("{}\u{1}", episode.workspace_scope);
            let rows = tx
                .scan_prefix(T_EPISODES, prefix.as_bytes())
                .map_err(db_err)?;
            let excess = rows.len().saturating_sub(EPISODE_RETENTION_DEFAULT);
            if excess > 0 {
                let mut decoded: Vec<(Vec<u8>, Episode)> = Vec::with_capacity(rows.len());
                for (k, bytes) in rows {
                    let e: Episode = serde_json::from_slice(&bytes)
                        .map_err(|e| PrimeCortexError::Storage(format!("episode decode: {e}")))?;
                    decoded.push((k, e));
                }
                // Eviction order: oldest passed first, then oldest.
                decoded.sort_by_key(|(_, e)| {
                    (
                        usize::from(e.outcome != EpisodeOutcome::Passed),
                        e.recorded_at,
                    )
                });
                for (k, _) in decoded.into_iter().take(excess) {
                    tx.delete(T_EPISODES, &k).map_err(db_err)?;
                }
            }
            Ok(key_id)
        })
    }

    /// All episodes in one workspace scope, oldest first.
    /// Empty scope matches rows stored without one (tests).
    pub fn episodes_for_scope(&self, scope: &str) -> Result<Vec<Episode>> {
        let prefix = if scope.is_empty() {
            String::new()
        } else {
            format!("{scope}\u{1}")
        };
        let rows = self
            .db_handle()
            .scan_prefix(T_EPISODES, prefix.as_bytes())
            .map_err(db_err)?;
        let mut out: Vec<Episode> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("episode decode: {e}")))?,
            );
        }
        out.sort_by_key(|e| e.recorded_at);
        Ok(out)
    }

    /// Episodes for a cwd's workspace fingerprint (core helper
    /// shape: caller resolves the scope string).
    pub fn all_episodes(&self, cwd: &str) -> Result<Vec<Episode>> {
        let scope =
            crate::fingerprint::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
        self.episodes_for_scope(&scope)
    }
}
