//! Pure-Rust memory store: hybrid recall (BM25 text relevance + recency +
//! confidence, optionally mixed with embedding cosine similarity),
//! dedup-on-upsert, decay, tag filtering and the knowledge-graph edges.
//!
//! Storage engine: the whole corpus lives in an in-memory
//! [`MemoryDbState`] behind an `RwLock` (so `MemoryStore` is `Send + Sync`
//! and every method takes `&self`). File-backed stores persist the state
//! as `PCMEM01`-headed JSON, written atomically (temp file + `sync_all` +
//! rename) on every committed mutation. Transactions are snapshot-based:
//! the outermost `with_tx` snapshots the state, rolls back to the
//! snapshot on error, and flushes to disk exactly once on success;
//! nested transactions (a transactional helper calling other store
//! methods) snapshot/restore the same way without flushing.
//!
//! Embeddings: each entry carries an optional `embedding` vector
//! (`MemoryEntry::embedding`), populated by
//! [`MemoryStore::backfill_embeddings`] (or directly via `upsert`) and
//! read by hybrid recall: when the query carries a vector and
//! [`RankWeights::vector`] is positive, cosine similarity mixes into the
//! score and strong vector hits surface even without a text match.
//! Without a query vector (or a zero vector weight) recall is exactly
//! the text/confidence/recency hybrid — unchanged.
//!
//! Storage notes:
//! - `entries` is the source of truth; the BM25 statistics are derived
//!   from the entry texts at recall time, so the index can never drift
//!   from the rows (no separate index to keep in sync).
//! - `normalized_text` + the `(kind, normalized_text)` grouping implement
//!   dedup: a second upsert of the same normalized text + kind merges
//!   into the existing row (confidence boost) instead of duplicating it.
//! - A file that starts with a foreign header (a legacy database from
//!   before this engine existed) is backed up to `<path>.sqlite.bak`
//!   and the store starts cleanly instead of failing to open.

use crate::expel::{POOL_FAILURE_TAG, POOL_SUCCESS_TAG};
use crate::graph::{Relation, RelationKind};
use crate::rank::{
    FusionMode, RecallQuery, ScoredEntry, contradiction_decay_factor, cosine_similarity,
    entity_boost, entity_match_weight, entry_entity_links, extract_query_entities, fts_match_query,
    normalize_bm25, normalize_bm25_sigmoid, normalize_text, passes_tag_filter,
    rescore_with_entity_utility, rescore_with_graph, rrf_fuse, score_hit_with_vector, tag_overlap,
    texts_contradict, utility_update,
};
use primecortex_provider::embeddings::Embedder;
use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::SystemTime;

/// Confidence gained when a duplicate upsert merges into an existing entry.
pub const DEDUP_BOOST: f32 = 0.08;
/// Confidence gained per explicit [`MemoryStore::reinforce`].
pub const REINFORCE_STEP: f32 = 0.05;
/// Default candidate pool for hybrid recall before the caller's `limit` cut.
const CANDIDATE_CAP: usize = 500;
/// Minimum cosine for a vector-only hit (no text match) to surface in
/// hybrid recall. Below this the entry stays out — a weak vector
/// resemblance must not crowd out real text matches.
const VECTOR_FLOOR: f32 = 0.35;
/// On-disk file header: every persisted store file starts with these
/// bytes followed by the JSON-serialized [`MemoryDbState`].
const FILE_HEADER: &[u8] = b"PCMEM01\n";

/// One stored memory entry: the public entry plus the store-internal
/// bookkeeping columns (dedup key and the undeayed confidence anchor
/// behind absolute `decay_stale` semantics, plus an insertion sequence
/// used as the stable row order for tie-breaks).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredMemoryEntry {
    pub(crate) entry: MemoryEntry,
    #[serde(default)]
    pub(crate) normalized_text: String,
    #[serde(default)]
    pub(crate) confidence_anchor: Option<f32>,
    #[serde(default)]
    pub(crate) seq: u64,
}

/// The complete persistable state of a [`MemoryStore`]: every memory
/// entry, every knowledge-graph edge, every entity link and every
/// lesson, serialized whole on each committed mutation (atomic rename,
/// so a crash mid-write leaves either the old or the new file, never a
/// torn one).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MemoryDbState {
    /// Next insertion sequence handed to a fresh entry row.
    #[serde(default)]
    pub(crate) next_seq: u64,
    /// All memory entries by id.
    #[serde(default)]
    pub(crate) entries: BTreeMap<String, StoredMemoryEntry>,
    /// Knowledge-graph edges, sorted by `(entry_id, relation, target_id)`.
    #[serde(default)]
    pub(crate) relations: Vec<StoredRelation>,
    /// Entity links, sorted by `(entity_tag, entry_id)`.
    #[serde(default)]
    pub(crate) entity_links: Vec<StoredEntityLink>,
    /// All lessons by id.
    #[serde(default)]
    pub(crate) lessons: BTreeMap<String, crate::lessons::Lesson>,
}

/// One stored knowledge-graph edge (the [`Relation`] row, serialized
/// flat so the state file stays plain JSON).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredRelation {
    pub(crate) entry_id: String,
    pub(crate) relation: String,
    pub(crate) target_id: String,
    pub(crate) weight_bits: u32,
}

impl StoredRelation {
    /// Key-triple comparison (identity), ignoring the weight payload.
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        self.entry_id
            .cmp(&other.entry_id)
            .then_with(|| self.relation.cmp(&other.relation))
            .then_with(|| self.target_id.cmp(&other.target_id))
    }

    fn weight(&self) -> f32 {
        f32::from_bits(self.weight_bits)
    }
    fn from_parts(entry_id: &str, relation: &str, target_id: &str, weight: f32) -> Self {
        Self {
            entry_id: entry_id.to_owned(),
            relation: relation.to_owned(),
            target_id: target_id.to_owned(),
            weight_bits: weight.to_bits(),
        }
    }
    fn to_relation(&self) -> Relation {
        Relation {
            entry_id: self.entry_id.clone(),
            relation: RelationKind::from_str_lossy(&self.relation),
            target_id: self.target_id.clone(),
            weight: self.weight(),
        }
    }
}

/// One stored entity link `(entity_tag, entry_id, weight)`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredEntityLink {
    pub(crate) entity_tag: String,
    pub(crate) entry_id: String,
    pub(crate) weight_bits: u32,
}

impl StoredEntityLink {
    /// Key-pair comparison (identity), ignoring the weight payload.
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        self.entity_tag
            .cmp(&other.entity_tag)
            .then_with(|| self.entry_id.cmp(&other.entry_id))
    }

    fn weight(&self) -> f32 {
        f32::from_bits(self.weight_bits)
    }
}

impl MemoryDbState {
    /// Insert or replace one edge (PK `(entry_id, relation, target_id)`),
    /// keeping `relations` sorted by the key triple (weight is payload,
    /// not part of the identity — see [`StoredRelation::cmp_key`]).
    pub(crate) fn upsert_relation(&mut self, rel: StoredRelation) {
        match self.relations.binary_search_by(|probe| probe.cmp_key(&rel)) {
            Ok(idx) => self.relations[idx] = rel,
            Err(idx) => self.relations.insert(idx, rel),
        }
    }

    /// Weight of a specific edge, if present.
    pub(crate) fn relation_weight(
        &self,
        entry_id: &str,
        relation: &str,
        target_id: &str,
    ) -> Option<f32> {
        self.relations
            .iter()
            .find(|r| r.entry_id == entry_id && r.relation == relation && r.target_id == target_id)
            .map(StoredRelation::weight)
    }

    /// Insert or replace one entity link (PK `(entity_tag, entry_id)`),
    /// keeping `entity_links` sorted by the key pair (weight is payload).
    pub(crate) fn upsert_entity_link(&mut self, link: StoredEntityLink) {
        match self
            .entity_links
            .binary_search_by(|probe| probe.cmp_key(&link))
        {
            Ok(idx) => self.entity_links[idx] = link,
            Err(idx) => self.entity_links.insert(idx, link),
        }
    }

    /// Remove every relation matching `pred`; returns how many went.
    pub(crate) fn retain_relations(&mut self, pred: impl Fn(&StoredRelation) -> bool) -> usize {
        let before = self.relations.len();
        self.relations.retain(|r| !pred(r));
        before - self.relations.len()
    }

    /// Remove every entity link matching `pred`; returns how many went.
    pub(crate) fn retain_entity_links(
        &mut self,
        pred: impl Fn(&StoredEntityLink) -> bool,
    ) -> usize {
        let before = self.entity_links.len();
        self.entity_links.retain(|l| !pred(l));
        before - self.entity_links.len()
    }
}

/// Identity of the on-disk file as last loaded/flushed by this instance,
/// used to notice external (other-process/other-instance) writes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: md.len(),
        modified: md.modified().ok(),
    })
}

/// Mutable interior of a [`MemoryStore`]: the state itself, the optional
/// backing file, the transaction nesting depth (flush suppression), and
/// the stamp of the file as this instance last saw it.
pub(crate) struct Inner {
    pub(crate) path: Option<PathBuf>,
    pub(crate) state: MemoryDbState,
    pub(crate) tx_depth: usize,
    stamp: Option<FileStamp>,
}

impl Inner {
    /// Atomically persist the current state (temp file + sync + rename)
    /// and refresh the loaded-file stamp.
    pub(crate) fn flush(&mut self) -> Result<()> {
        if let Some(path) = self.path.clone() {
            write_state_atomic(&path, &self.state)?;
            self.stamp = file_stamp(&path);
        }
        Ok(())
    }

    /// Flush only outside a transaction: inside `with_tx` the outermost
    /// frame flushes once on commit (and nothing is flushed on rollback).
    pub(crate) fn maybe_flush(&mut self) -> Result<()> {
        if self.tx_depth == 0 {
            self.flush()?;
        }
        Ok(())
    }
}

/// Local-first memory store. `Send + Sync`, all methods take `&self`:
/// interior locking keeps a single coherent state even under concurrent
/// readers and (serialized) writers.
pub struct MemoryStore {
    inner: RwLock<Inner>,
    /// Serializes outermost transactions across threads. The holding
    /// thread re-enters freely (nested `with_tx` on the same thread is
    /// detected via [`TX_DEPTH`]); other threads wait for the current
    /// outermost transaction to finish before snapshotting.
    tx_mutex: Mutex<()>,
}

thread_local! {
    /// Per-thread `with_tx` nesting depth per store instance (keyed by
    /// the store's address; entries are removed when the outermost
    /// frame exits, so no stale keys survive).
    static TX_DEPTH: std::cell::RefCell<HashMap<usize, usize>> =
        std::cell::RefCell::new(HashMap::new());
}

fn poison_err<T>(_: std::sync::PoisonError<T>) -> PrimeCortexError {
    PrimeCortexError::Storage("memory store lock poisoned".into())
}

fn storage_io(context: &str, e: &std::io::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(format!("{context}: {e}"))
}

/// Serialize `state` behind the `PCMEM01` header and atomically replace
/// `path` with it: write `<path>.tmp.<pid>.<seq>`, `sync_all`, rename.
fn write_state_atomic(path: &Path, state: &MemoryDbState) -> Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let mut bytes = Vec::with_capacity(FILE_HEADER.len() + 4096);
    bytes.extend_from_slice(FILE_HEADER);
    bytes.extend_from_slice(&serde_json::to_vec(state)?);
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(tmp_name);
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_io(&format!("persist {}", path.display()), &e));
    }
    // Best-effort parent-directory sync so the rename itself is durable.
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".sqlite.bak");
    PathBuf::from(name)
}

/// Load the persisted state at `path`. Returns `None` for a missing or
/// empty file and for a foreign-format file (which is backed up to
/// `<path>.sqlite.bak` first, so the caller's fresh store never
/// silently destroys the old bytes); `Err` only for real I/O failures
/// or a corrupt `PCMEM01` payload.
fn load_state_from_path(path: &Path) -> Result<Option<MemoryDbState>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(storage_io(&format!("read {}", path.display()), &e)),
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    if let Some(payload) = bytes.strip_prefix(FILE_HEADER) {
        let state: MemoryDbState = serde_json::from_slice(payload)
            .map_err(|e| PrimeCortexError::Storage(format!("parse {}: {e}", path.display())))?;
        return Ok(Some(state));
    }
    // Any non-PCMEM01 file (legacy magic or foreign junk) is backed up
    // and the store starts clean — never parsed, never crashing open.
    let bak = backup_path(path);
    if std::fs::rename(path, &bak).is_err() {
        std::fs::copy(path, &bak)
            .map_err(|e| storage_io(&format!("back up legacy {}", path.display()), &e))?;
        let _ = std::fs::remove_file(path);
    }
    Ok(None)
}

/// Heal derived state after loading a file built by older/other writers:
/// recompute every `normalized_text` from its text, merge pre-existing
/// duplicate `(kind, normalized_text)` rows (relations re-pointed at
/// the survivor), then rebuild all entity links from `entity:` tags.
fn cleanup_state(state: &mut MemoryDbState) {
    for stored in state.entries.values_mut() {
        stored.normalized_text = normalize_text(&stored.entry.text);
    }
    dedupe_existing(state);
    let ids: Vec<String> = state.entries.keys().cloned().collect();
    for id in ids {
        if let Some(stored) = state.entries.get(&id) {
            let tags = stored.entry.tags.clone();
            let text = stored.entry.text.clone();
            refresh_entity_links(state, &id, &tags, &text);
        }
    }
}

impl MemoryStore {
    /// Open (creating if needed) the store at `path`, or an ephemeral
    /// in-memory store for `:memory:`.
    ///
    /// A `PCMEM01` file is loaded and healed (see `cleanup_state`). A
    /// legacy-format file is backed up to `<path>.sqlite.bak` and the
    /// store starts cleanly on top of it. A missing path gets a fresh
    /// store, persisted immediately so later opens see the file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Self::in_memory();
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| storage_io(&format!("create {}", parent.display()), &e))?;
        }
        let loaded = load_state_from_path(path)?;
        let had_file = loaded.is_some();
        let mut state = loaded.unwrap_or_default();
        let mut changed = !had_file;
        if had_file {
            let before = state.clone();
            cleanup_state(&mut state);
            changed = before != state;
        }
        let store = Self {
            inner: RwLock::new(Inner {
                path: Some(path.to_path_buf()),
                state,
                tx_depth: 0,
                stamp: file_stamp(path),
            }),
            tx_mutex: Mutex::new(()),
        };
        if changed {
            store.write_inner()?.flush()?;
        }
        Ok(store)
    }

    /// An ephemeral in-memory store (tests, evals) — nothing touches disk.
    pub fn in_memory() -> Result<Self> {
        Ok(Self {
            inner: RwLock::new(Inner {
                path: None,
                state: MemoryDbState::default(),
                tx_depth: 0,
                stamp: None,
            }),
            tx_mutex: Mutex::new(()),
        })
    }

    /// Run `f` as one snapshot transaction: the state is cloned before
    /// `f` runs; on `Err` the snapshot is restored (nothing persists,
    /// nothing was flushed), on `Ok` the outermost frame flushes to
    /// disk exactly once. Nested calls on the same thread (e.g. the
    /// playbook outcome recorder calling `upsert` inside its
    /// transaction) snapshot/restore the same way and never flush
    /// early, so composition stays atomic. Crate-visible so composite
    /// helpers in sibling modules can group several store calls.
    pub(crate) fn with_tx<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let key = std::ptr::from_ref(self) as usize;
        let outermost = TX_DEPTH.with(|depths| !depths.borrow().contains_key(&key));
        let _guard = if outermost {
            Some(self.tx_mutex.lock().map_err(poison_err)?)
        } else {
            None
        };
        let snapshot = {
            self.ensure_fresh()?;
            let mut guard = self.write_inner()?;
            guard.tx_depth += 1;
            guard.state.clone()
        };
        TX_DEPTH.with(|depths| {
            *depths.borrow_mut().entry(key).or_insert(0) += 1;
        });
        let result = f();
        TX_DEPTH.with(|depths| {
            let mut depths = depths.borrow_mut();
            if let Some(depth) = depths.get_mut(&key) {
                *depth -= 1;
                if *depth == 0 {
                    depths.remove(&key);
                }
            }
        });
        let mut guard = self.write_inner()?;
        guard.tx_depth = guard.tx_depth.saturating_sub(1);
        match result {
            Ok(value) => {
                if guard.tx_depth == 0 {
                    guard.flush()?;
                }
                Ok(value)
            }
            Err(e) => {
                guard.state = snapshot;
                Err(e)
            }
        }
    }

    /// Read guard on the interior (crate-visible for `lessons`).
    pub(crate) fn read_inner(&self) -> Result<std::sync::RwLockReadGuard<'_, Inner>> {
        self.inner.read().map_err(poison_err)
    }

    /// Write guard on the interior (crate-visible for `lessons`).
    pub(crate) fn write_inner(&self) -> Result<std::sync::RwLockWriteGuard<'_, Inner>> {
        self.inner.write().map_err(poison_err)
    }

    /// Reload the on-disk state when the backing file changed outside
    /// this instance (another process or a second `MemoryStore` on the
    /// same path). Skipped inside a transaction, where the snapshot —
    /// not the file — is the rollback authority.
    pub(crate) fn ensure_fresh(&self) -> Result<()> {
        let (path, stamp, depth) = {
            let guard = self.read_inner()?;
            (guard.path.clone(), guard.stamp.clone(), guard.tx_depth)
        };
        let Some(path) = path else {
            return Ok(());
        };
        if depth > 0 || file_stamp(&path) == stamp {
            return Ok(());
        }
        let fresh = load_state_from_path(&path)?.unwrap_or_default();
        let mut guard = self.write_inner()?;
        if guard.tx_depth > 0 || file_stamp(&path) == guard.stamp {
            return Ok(());
        }
        guard.state = fresh;
        guard.stamp = file_stamp(&path);
        Ok(())
    }

    /// A consistent clone of the whole state (after the freshness
    /// check), for read paths that compute over many rows unlocked.
    pub(crate) fn snapshot_state(&self) -> Result<MemoryDbState> {
        self.ensure_fresh()?;
        Ok(self.read_inner()?.state.clone())
    }

    /// Insert an entry, or merge it into an existing one when another entry
    /// already carries the same normalized text + kind. A merge keeps the
    /// existing id, takes `max(confidence)` plus [`DEDUP_BOOST`] (capped at
    /// 1.0), unions the tags, takes `max(last_used_at)` /
    /// `min(created_at)`, merges importance (max) and insight counts
    /// (sum), re-points the retired row's relations at the survivor
    /// (no dangling edges), and refreshes `last_used_at` — recurrence is
    /// evidence, not a duplicate row. Entries whose text normalizes to empty
    /// never dedup. Re-upserting the *same id* is a plain replace of all
    /// fields with the incoming values.
    ///
    /// The whole operation (precheck, merge/repoint or insert, entity-link
    /// refresh) runs in one snapshot transaction, so a partial update
    /// can never persist.
    ///
    /// Returns the id of the row that now holds the entry.
    pub fn upsert(&self, entry: &MemoryEntry) -> Result<String> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            upsert_inner(&mut guard.state, entry)
        })
    }

    /// Hybrid recall: text relevance + recency + confidence (+ tag overlap
    /// + optional embedding cosine), combined by [`RecallQuery`] weights
    ///   and sorted by total score.
    ///
    /// - Non-empty query: entries whose tokenized text matches a query
    ///   term (or phrase), ranked by BM25 over the whole corpus. With a
    ///   query vector (`query.query_vector`) and a positive
    ///   `weights.vector`, cosine similarity mixes in and strong
    ///   vector-only hits (cosine >= [`VECTOR_FLOOR`]) that text missed
    ///   are merged in (their text term is 0.0 — they ranked on vectors
    ///   only).
    /// - Empty query: all entries ranked by score (text term neutral 1.0);
    ///   a query vector still mixes in when configured.
    /// - Tag filter: entries must carry at least one of `query.tags`.
    ///   Applies to vector-only hits too.
    /// - ExpeL pool trajectories (tagged `expel:success`/`expel:failure`)
    ///   are excluded from default recall; they surface only when the
    ///   query explicitly filters by an `expel:` tag. Insights stay
    ///   visible as before.
    /// - `limit` caps the returned list (clamped to 1..=100).
    ///
    /// Without a query vector (or with `weights.vector == 0.0`) behavior
    /// is exactly the pre-vector text hybrid.
    pub fn recall_scored(
        &self,
        query: &RecallQuery,
        limit: usize,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        self.recall_scored_at(query, limit, None)
    }

    /// [`MemoryStore::recall_scored`] with an optional bi-temporal
    /// as-of filter: when `as_of` is set, only entries whose valid-time
    /// *and* transaction-time intervals contain the instant survive
    /// (see [`MemoryEntry::is_valid_at`]); `None` is the plain current
    /// view. The tag/as-of (and pool) filters are applied *before* the
    /// candidate cap, so a target outside the newest/best 500 rows is
    /// still found; a final retain pass keeps the same guarantee for
    /// graph neighbours merged in afterwards.
    fn recall_scored_at(
        &self,
        query: &RecallQuery,
        limit: usize,
        as_of: Option<i64>,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        let limit = limit.clamp(1, 100);
        let cap = CANDIDATE_CAP.max(limit);
        let state = self.snapshot_state()?;
        let vector_active = query.weights.vector > 0.0 && query.query_vector.is_some();
        let mut scored: Vec<ScoredEntry<MemoryEntry>> = match query_terms(&query.query) {
            Some(terms) => bm25_seeds(&state, query, as_of, &terms, cap),
            None => {
                // Empty query: filter first, then `ORDER BY last_used_at`
                // + cap only ever see rows that pass.
                let mut rows: Vec<&StoredMemoryEntry> = state
                    .entries
                    .values()
                    .filter(|s| entry_passes_filters(&s.entry, &query.tags, as_of))
                    .collect();
                rows.sort_by(|a, b| {
                    b.entry
                        .last_used_at
                        .cmp(&a.entry.last_used_at)
                        .then_with(|| b.seq.cmp(&a.seq))
                });
                rows.truncate(cap);
                rows.into_iter()
                    .map(|stored| {
                        let entry = stored.entry.clone();
                        let cosine = entry_cosine(&entry, query);
                        let score = score_hit_with_vector(
                            1.0,
                            entry.confidence,
                            entry.last_used_at,
                            tag_overlap(&entry.tags, &query.tags),
                            query,
                            cosine,
                        );
                        ScoredEntry {
                            entry,
                            score,
                            bm25: None,
                            cosine,
                        }
                    })
                    .collect()
            }
        };
        if vector_active {
            merge_vector_only_hits(&state, query, as_of, &mut scored);
        }
        // Entity boost + utility blend (opt-in via weights; with both at
        // 0.0 this block is skipped and scores are bit-identical).
        if query.weights.entity > 0.0 || query.weights.utility > 0.0 {
            apply_entity_and_utility(&state, query, &mut scored);
        }
        // Graph expansion + contradiction decay (default-on via
        // `weights.graph > 0.0`; with no edges and no contradicting
        // newer entries every score is bit-identical to before).
        if query.weights.graph > 0.0 {
            apply_graph_and_contradictions(&state, query, as_of, &mut scored);
        }
        // RRF fusion (opt-in): replaces totals with normalised fused
        // scores; the weighted-sum default path never enters here.
        if query.weights.fusion == FusionMode::Rrf {
            apply_rrf_fusion(&mut scored);
        }
        // Bi-temporal as-of retain (safety net for entries merged in
        // after the seed fetch — graph neighbours — and for the plain
        // path; seeds already passed the predicate. Plain
        // recall_scored/recall keep the unfiltered current view).
        if let Some(as_of) = as_of {
            scored.retain(|s| s.entry.is_valid_at(as_of));
        }
        scored.sort_by(|a, b| {
            b.score
                .total
                .partial_cmp(&a.score.total)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.entry.last_used_at.cmp(&a.entry.last_used_at))
                .then_with(|| {
                    b.entry
                        .confidence
                        .partial_cmp(&a.entry.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.entry.id.to_string().cmp(&b.entry.id.to_string()))
        });
        scored.truncate(limit);
        Ok(scored)
    }

    /// Compatibility wrapper: ranked entries only (no scores), using the
    /// default weights evaluated now. Kept so existing callers keep working.
    /// No vector signal (weights.vector = 0.0): exactly the text hybrid.
    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let now = chrono::Utc::now().timestamp();
        let q = RecallQuery::at(query, now);
        Ok(self
            .recall_scored(&q, limit)?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }

    /// As-of recall: hybrid recall as it was valid at instant `as_of`
    /// (unix seconds). Candidates must satisfy the bi-temporal
    /// predicate: `valid_from <= as_of < valid_until` (with
    /// `valid_from` falling back to `created_at`, open ends otherwise)
    /// *and* `created_at <= as_of < expired_at`. Recency/confidence
    /// terms are evaluated at `as_of` (the query's `now`). Plain
    /// [`MemoryStore::recall`] is unchanged and applies no temporal
    /// filter (current view).
    pub fn recall_as_of(&self, query: &str, limit: usize, as_of: i64) -> Result<Vec<MemoryEntry>> {
        let q = RecallQuery::at(query, as_of);
        Ok(self
            .recall_scored_at(&q, limit, Some(as_of))?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }

    /// Embed every entry that has no stored vector yet (and refresh
    /// entries whose embedding dimension differs from the embedder's)
    /// and persist the vectors. Returns how many rows were (re)embedded.
    ///
    /// Embedder failures abort the backfill with the provider error.
    /// Each vector is persisted as soon as it is embedded (the embed
    /// calls are network awaits and cannot hold a transaction open),
    /// so a failure mid-run leaves the already-embedded rows embedded
    /// — a re-run simply resumes on the remaining rows. Entries already
    /// carrying a matching-dimension vector are left alone.
    pub async fn backfill_embeddings(&self, embedder: &dyn Embedder) -> Result<usize> {
        let state = self.snapshot_state()?;
        let mut by_seq: Vec<&StoredMemoryEntry> = state.entries.values().collect();
        by_seq.sort_by_key(|s| s.seq);
        let rows: Vec<(String, String, Option<Vec<f32>>)> = by_seq
            .into_iter()
            .map(|s| {
                (
                    s.entry.id.to_string(),
                    s.entry.text.clone(),
                    s.entry.embedding.clone(),
                )
            })
            .collect();
        let want_dim = embedder.dimension();
        let mut done = 0usize;
        for (id, text, current) in rows {
            if let Some(vec) = &current
                && (want_dim == 0 || vec.len() == want_dim)
            {
                continue;
            }
            let vector = embedder.embed(&text).await?;
            let mut guard = self.write_inner()?;
            if let Some(stored) = guard.state.entries.get_mut(&id) {
                stored.entry.embedding = Some(vector);
            }
            guard.maybe_flush()?;
            done += 1;
        }
        Ok(done)
    }

    /// Close the bi-temporal intervals of `old_id` because `new_id`
    /// supersedes it: the old row's `valid_until` becomes the new row's
    /// `valid_from` (falling back to the new row's `created_at` when no
    /// explicit validity start was set) and its `expired_at` becomes
    /// now (the transaction instant at which the supersession was
    /// recorded — deliberately the wall clock, so `expired_at` stays a
    /// recording-time fact even for back-dated validity intervals).
    /// The old row is kept (history stays queryable via
    /// [`MemoryStore::recall_as_of`]); only its intervals close.
    /// Errors when either id is unknown or both ids are equal.
    /// `add_relation` with [`RelationKind::Supersedes`] calls this for
    /// the edge's target automatically.
    pub fn apply_supersession(&self, new_id: &str, old_id: &str) -> Result<()> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            apply_supersession_inner(&mut guard.state, new_id, old_id)
        })
    }

    /// Record a reuse outcome for one entry (MemRL-style): its learned
    /// utility moves toward `reward` via `Q <- Q + 0.1 * (r - Q)`
    /// (starting from neutral `0.5` when unscored), clamped to
    /// `[0, 1]` — see [`utility_update`]. Errors when the entry does
    /// not exist. Positive `utility` weight in ranking then blends
    /// the learned Q into the score.
    pub fn record_memory_outcome(&self, entry_id: &str, reward: f32) -> Result<()> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            let Some(stored) = guard.state.entries.get_mut(entry_id) else {
                return Err(PrimeCortexError::NotFound(format!(
                    "memory entry not found: {entry_id}"
                )));
            };
            let next = utility_update(stored.entry.q_utility, reward);
            stored.entry.q_utility = Some(next);
            Ok(())
        })
    }

    /// Reinforce an entry after successful reuse (raises confidence, bumps time).
    ///
    /// The step applies to the undeayed anchor (`confidence_anchor`,
    /// falling back to the stored confidence for legacy rows) and the
    /// result becomes the new anchor at `now`: reuse revalidates the
    /// entry, so a previously decay-persisted drop does not permanently
    /// cap it — and [`MemoryStore::decay_stale`] stays absolute from
    /// the new anchor. Unknown ids remain a silent no-op (historical
    /// behaviour callers rely on).
    pub fn reinforce(&self, id: &str) -> Result<()> {
        self.ensure_fresh()?;
        let now = chrono::Utc::now().timestamp();
        let mut guard = self.write_inner()?;
        let mut changed = false;
        if let Some(stored) = guard.state.entries.get_mut(id) {
            let base = stored.confidence_anchor.unwrap_or(stored.entry.confidence);
            let next = (base + REINFORCE_STEP).min(1.0);
            stored.entry.confidence = next;
            stored.confidence_anchor = Some(next);
            stored.entry.last_used_at = now;
            changed = true;
        }
        if changed {
            guard.maybe_flush()?;
        }
        Ok(())
    }

    /// Decay stale entries in place with **absolute** semantics: every
    /// entry not used for at least `min_age_secs` gets its stored
    /// confidence set to
    /// `confidence_anchor * decay_factor(now - last_used_at, half_life, floor)`
    /// (clamped to `[0, 1]`; `floor` floors the decay *factor*, not the
    /// resulting confidence). `confidence_anchor` is the undeayed
    /// confidence basis written by upsert/reinforce/dedup-merge; for
    /// legacy rows without one, the first decay call anchors at the
    /// then-stored confidence.
    ///
    /// Because the result is recomputed from the anchor — never from
    /// the previously decayed value — repeated calls with the same
    /// evidence are idempotent (same `now` ⇒ same confidence, and the
    /// second call reports `changed = 0`), while a later `now` decays
    /// further in absolute terms. The old compounding behaviour
    /// (`0.8 → 0.2 → 0.05 → 0.0125` on identical calls) is gone.
    /// Returns how many rows actually changed value.
    ///
    /// Ranking already discounts age via the recency term; this is the
    /// persisted counterpart for long-term hygiene (curator-style).
    /// The whole scan+update runs in one snapshot transaction.
    pub fn decay_stale(
        &self,
        now: i64,
        half_life_secs: i64,
        min_age_secs: i64,
        floor: f32,
    ) -> Result<usize> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            Ok(decay_stale_inner(
                &mut guard.state,
                now,
                half_life_secs,
                min_age_secs,
                floor,
            ))
        })
    }

    /// Fetch one entry by id.
    pub fn get(&self, id: &str) -> Result<Option<MemoryEntry>> {
        self.ensure_fresh()?;
        let guard = self.read_inner()?;
        Ok(guard.state.entries.get(id).map(|s| s.entry.clone()))
    }

    /// Add (or replace) a knowledge-graph edge. Both endpoints must exist;
    /// self-edges are rejected. Re-adding the same edge replaces its weight.
    /// Endpoint checks, the edge write and the supersession interval
    /// closing run in one snapshot transaction, so an edge can never
    /// persist without its temporal effect (or vice versa).
    pub fn add_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
        weight: f32,
    ) -> Result<()> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            let state = &mut guard.state;
            if entry_id == target_id {
                return Err(PrimeCortexError::InvalidInput(
                    "memory relation must not be a self-edge".into(),
                ));
            }
            for endpoint in [entry_id, target_id] {
                if !state.entries.contains_key(endpoint) {
                    return Err(PrimeCortexError::NotFound(format!(
                        "memory entry not found: {endpoint}"
                    )));
                }
            }
            state.upsert_relation(StoredRelation::from_parts(
                entry_id,
                relation.as_str(),
                target_id,
                weight,
            ));
            if relation == RelationKind::Supersedes {
                apply_supersession_inner(state, entry_id, target_id)?;
            }
            Ok(())
        })
    }

    /// Remove one edge. Returns whether an edge was deleted.
    pub fn remove_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
    ) -> Result<bool> {
        self.ensure_fresh()?;
        let mut guard = self.write_inner()?;
        let removed = guard.state.retain_relations(|r| {
            r.entry_id == entry_id && r.relation == relation.as_str() && r.target_id == target_id
        }) > 0;
        if removed {
            guard.maybe_flush()?;
        }
        Ok(removed)
    }

    /// All outgoing edges of one entry, ordered by relation then target.
    pub fn relations_of(&self, entry_id: &str) -> Result<Vec<Relation>> {
        self.ensure_fresh()?;
        let guard = self.read_inner()?;
        Ok(guard
            .state
            .relations
            .iter()
            .filter(|r| r.entry_id == entry_id)
            .map(StoredRelation::to_relation)
            .collect())
    }

    /// All incoming edges pointing at one entry.
    pub fn relations_to(&self, target_id: &str) -> Result<Vec<Relation>> {
        self.ensure_fresh()?;
        let guard = self.read_inner()?;
        let mut out: Vec<Relation> = guard
            .state
            .relations
            .iter()
            .filter(|r| r.target_id == target_id)
            .map(StoredRelation::to_relation)
            .collect();
        out.sort_by(|a, b| {
            a.relation
                .as_str()
                .cmp(b.relation.as_str())
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        });
        Ok(out)
    }

    /// All edges of one kind (e.g. every `contradicts` edge), weight-desc.
    pub fn relations_by_kind(&self, relation: RelationKind) -> Result<Vec<Relation>> {
        self.ensure_fresh()?;
        let guard = self.read_inner()?;
        let wanted = relation.as_str();
        let mut out: Vec<Relation> = guard
            .state
            .relations
            .iter()
            .filter(|r| r.relation == wanted)
            .map(StoredRelation::to_relation)
            .collect();
        out.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.entry_id.cmp(&b.entry_id))
                .then_with(|| a.target_id.cmp(&b.target_id))
        });
        Ok(out)
    }

    /// Delete one entry (and its edges). Returns whether a row existed.
    /// Relations/links and the entry itself are removed in one
    /// transaction (links/edges first), so nothing can dangle.
    pub fn delete(&self, id: &str) -> Result<bool> {
        self.with_tx(|| {
            let mut guard = self.write_inner()?;
            let state = &mut guard.state;
            state.retain_relations(|r| r.entry_id == id || r.target_id == id);
            state.retain_entity_links(|l| l.entry_id == id);
            Ok(state.entries.remove(id).is_some())
        })
    }

    /// Newest `limit` entries (Generative-Agents memory stream order:
    /// most recently used first). Used by reflection triggers.
    pub fn recent_entries(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
        let scored = self.recall_scored(&q, limit.clamp(1, 100))?;
        Ok(scored.into_iter().map(|s| s.entry).collect())
    }

    /// Additive explicit-tag lookup (state-signature retrieval):
    /// every entry carrying at least one of `tags` (any-of,
    /// case-insensitive), most recently used first, `limit` clamped to
    /// 1..=500.
    ///
    /// Unlike [`MemoryStore::recall_scored`] this helper applies NO
    /// pool-visibility exclusion: it is an explicit caller-side tag
    /// query, the same admissibility an `expel:`-filtered recall
    /// already grants. Callers doing state retrieval filter/score
    /// the rows themselves (repo hard filter, token overlap).
    pub fn entries_with_any_tag(&self, tags: &[String], limit: usize) -> Result<Vec<MemoryEntry>> {
        let limit = limit.clamp(1, 500);
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let state = self.snapshot_state()?;
        let mut rows: Vec<&StoredMemoryEntry> = state
            .entries
            .values()
            .filter(|s| {
                s.entry
                    .tags
                    .iter()
                    .any(|t| tags.iter().any(|w| w.eq_ignore_ascii_case(t)))
            })
            .collect();
        rows.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        rows.truncate(limit);
        Ok(rows.into_iter().map(|s| s.entry.clone()).collect())
    }

    /// Number of stored entries.
    pub fn len(&self) -> Result<usize> {
        self.ensure_fresh()?;
        Ok(self.read_inner()?.state.entries.len())
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Rebuild the entity links for one entry from its `entity:` tags (see
/// [`crate::rank::entry_entity_links`] for the primary/secondary
/// weighting). Called on every upsert path (insert, replace,
/// dedup-merge) so links never outlive their tags.
pub(crate) fn refresh_entity_links(
    state: &mut MemoryDbState,
    entry_id: &str,
    tags: &[String],
    text: &str,
) {
    state.retain_entity_links(|l| l.entry_id == entry_id);
    for (tag, weight) in entry_entity_links(tags, text) {
        state.upsert_entity_link(StoredEntityLink {
            entity_tag: tag,
            entry_id: entry_id.to_owned(),
            weight_bits: weight.to_bits(),
        });
    }
}

/// Re-point every relation touching `from_id` at `to_id` (used when
/// `from_id` is merged away into `to_id`), then delete `from_id`'s
/// remaining edges. Colliding edges keep the stronger weight; edges
/// that would become self-edges on the survivor (including
/// `from <-> to` edges) are dropped. No dangling edges: after this
/// call nothing references `from_id` any more.
pub(crate) fn repoint_relations(state: &mut MemoryDbState, from_id: &str, to_id: &str) {
    let outgoing: Vec<StoredRelation> = state
        .relations
        .iter()
        .filter(|r| r.entry_id == from_id)
        .cloned()
        .collect();
    for rel in outgoing {
        let tgt = if rel.target_id == from_id {
            to_id.to_owned()
        } else {
            rel.target_id.clone()
        };
        if tgt == to_id {
            continue; // would become a self-edge on the survivor
        }
        let w = rel.weight();
        let best = state
            .relation_weight(to_id, &rel.relation, &tgt)
            .map_or(w, |e| e.max(w));
        state.upsert_relation(StoredRelation::from_parts(to_id, &rel.relation, &tgt, best));
    }
    state.retain_relations(|r| r.entry_id == from_id);
    let incoming: Vec<StoredRelation> = state
        .relations
        .iter()
        .filter(|r| r.target_id == from_id)
        .cloned()
        .collect();
    for rel in incoming {
        if rel.entry_id == to_id || rel.entry_id == from_id {
            continue; // survivor self-edge or the merged row itself
        }
        let w = rel.weight();
        let best = state
            .relation_weight(&rel.entry_id, &rel.relation, to_id)
            .map_or(w, |e| e.max(w));
        state.upsert_relation(StoredRelation::from_parts(
            &rel.entry_id,
            &rel.relation,
            to_id,
            best,
        ));
    }
    state.retain_relations(|r| r.target_id == from_id);
    state.retain_relations(|r| r.entry_id == r.target_id);
}

/// Merge pre-existing duplicate (kind, normalized text) rows: the most
/// recently used row survives with max confidence + boost; relations of
/// merged rows are re-pointed at the survivor. Runs at open so a file
/// carrying duplicates (written by older/concurrent writers) heals.
pub(crate) fn dedupe_existing(state: &mut MemoryDbState) {
    // Iterate duplicate groups until none remain (bounded: groups
    // shrink by >=1 per pass).
    for _ in 0..10_000 {
        let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for (id, stored) in &state.entries {
            if !stored.normalized_text.is_empty() {
                let kind = kind_str(stored.entry.kind);
                groups
                    .entry((kind.to_owned(), stored.normalized_text.clone()))
                    .or_default()
                    .push(id.clone());
            }
        }
        let Some((_, members)) = groups.into_iter().find(|(_, ids)| ids.len() > 1) else {
            break;
        };
        let mut members: Vec<StoredMemoryEntry> = members
            .iter()
            .filter_map(|id| state.entries.get(id).cloned())
            .collect();
        // Survivor order: last_used_at DESC, confidence DESC, seq DESC.
        members.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| {
                    b.entry
                        .confidence
                        .partial_cmp(&a.entry.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.seq.cmp(&a.seq))
        });
        let Some(survivor) = members.first() else {
            break;
        };
        let keep_id = survivor.entry.id.to_string();
        let keep_text = survivor.entry.text.clone();
        let mut merged_entry = survivor.entry.clone();
        for loser in &members[1..] {
            let loser_id = loser.entry.id.to_string();
            // Same merge rule as the runtime dedup in `upsert`:
            // tags union (case-insensitive), importance takes the max,
            // insight counts add up, the embedding and the optional
            // v2 fields fall back to the loser's value only when the
            // survivor has none.
            merged_entry.confidence = merged_entry.confidence.max(loser.entry.confidence);
            merged_entry.last_used_at = merged_entry.last_used_at.max(loser.entry.last_used_at);
            merged_entry.created_at = merged_entry.created_at.min(loser.entry.created_at);
            for t in &loser.entry.tags {
                if !merged_entry.tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                    merged_entry.tags.push(t.clone());
                }
            }
            if merged_entry.embedding.is_none() {
                merged_entry.embedding = loser.entry.embedding.clone();
            }
            merged_entry.importance = match (merged_entry.importance, loser.entry.importance) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            merged_entry.insight_count =
                match (merged_entry.insight_count, loser.entry.insight_count) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
            if merged_entry.valid_from.is_none() {
                merged_entry.valid_from = loser.entry.valid_from;
            }
            if merged_entry.valid_until.is_none() {
                merged_entry.valid_until = loser.entry.valid_until;
            }
            if merged_entry.expired_at.is_none() {
                merged_entry.expired_at = loser.entry.expired_at;
            }
            if merged_entry.source_text.is_none() {
                merged_entry.source_text = loser.entry.source_text.clone();
            }
            if merged_entry.state_key.is_none() {
                merged_entry.state_key = loser.entry.state_key.clone();
            }
            if merged_entry.q_utility.is_none() {
                merged_entry.q_utility = loser.entry.q_utility;
            }
            repoint_relations(state, &loser_id, &keep_id);
            state.retain_entity_links(|l| l.entry_id == loser_id);
            state.entries.remove(&loser_id);
        }
        merged_entry.confidence = (merged_entry.confidence + DEDUP_BOOST).min(1.0);
        let merged_anchor = Some(merged_entry.confidence);
        if let Some(stored) = state.entries.get_mut(&keep_id) {
            stored.entry = merged_entry;
            stored.confidence_anchor = merged_anchor;
        }
        state.retain_relations(|r| r.entry_id == r.target_id);
        let keep_tags = state
            .entries
            .get(&keep_id)
            .map_or_else(Vec::new, |s| s.entry.tags.clone());
        refresh_entity_links(state, &keep_id, &keep_tags, &keep_text);
    }
}

fn kind_str(k: MemoryKind) -> &'static str {
    match k {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
        MemoryKind::Insight => "insight",
    }
}

fn upsert_inner(state: &mut MemoryDbState, entry: &MemoryEntry) -> Result<String> {
    let id = entry.id.to_string();
    let norm = normalize_text(&entry.text);
    if !norm.is_empty() {
        let existing_id = state
            .entries
            .values()
            .find(|s| {
                s.entry.id.to_string() != id
                    && s.entry.kind == entry.kind
                    && s.normalized_text == norm
            })
            .map(|s| s.entry.id.to_string());
        if let Some(keep_id) = existing_id {
            let (merged_entry, merged_anchor) = {
                let keep = state
                    .entries
                    .get(&keep_id)
                    .ok_or_else(|| PrimeCortexError::Storage("dedup survivor vanished".into()))?;
                let mut merged_tags = keep.entry.tags.clone();
                for t in &entry.tags {
                    if !merged_tags.iter().any(|m| m.eq_ignore_ascii_case(t)) {
                        merged_tags.push(t.clone());
                    }
                }
                let boosted =
                    ((keep.entry.confidence).max(entry.confidence) + DEDUP_BOOST).min(1.0);
                let mut merged = keep.entry.clone();
                merged.confidence = boosted;
                merged.tags = merged_tags;
                merged.last_used_at = keep.entry.last_used_at.max(entry.last_used_at);
                merged.created_at = keep.entry.created_at.min(entry.created_at);
                merged.text = entry.text.clone();
                // Keep the survivor's vector unless the incoming entry
                // actually carries one (a re-upsert without an embedding
                // must not wipe a backfilled vector).
                if entry.embedding.is_some() {
                    merged.embedding = entry.embedding.clone();
                }
                // Counts merge, never silently drop the incoming side:
                // importance is a rating (max), insight_count is a tally
                // of sightings (sum) — ExpeL `Add` of an existing text
                // must not lose either count.
                merged.importance = match (keep.entry.importance, entry.importance) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                merged.insight_count = match (keep.entry.insight_count, entry.insight_count) {
                    (Some(a), Some(b)) => Some(a + b),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if entry.valid_from.is_some() {
                    merged.valid_from = entry.valid_from;
                }
                if entry.valid_until.is_some() {
                    merged.valid_until = entry.valid_until;
                }
                if entry.expired_at.is_some() {
                    merged.expired_at = entry.expired_at;
                }
                if entry.source_text.is_some() {
                    merged.source_text = entry.source_text.clone();
                }
                if entry.state_key.is_some() {
                    merged.state_key = entry.state_key.clone();
                }
                if entry.q_utility.is_some() {
                    merged.q_utility = entry.q_utility;
                }
                (merged, Some(boosted))
            };
            let merged_text = merged_entry.text.clone();
            let merged_tags = merged_entry.tags.clone();
            // Retire the caller's stray row (if any): re-point its
            // relations at the survivor FIRST so nothing dangles, then
            // delete the row and its entity links. All inside the
            // upsert transaction.
            repoint_relations(state, &id, &keep_id);
            if id != keep_id {
                state.entries.remove(&id);
                state.retain_entity_links(|l| l.entry_id == id);
            }
            if let Some(stored) = state.entries.get_mut(&keep_id) {
                stored.entry = merged_entry.clone();
                stored.confidence_anchor = merged_anchor;
            }
            refresh_entity_links(state, &keep_id, &merged_tags, &merged_text);
            return Ok(keep_id);
        }
    }
    // Plain insert / same-id replace of all fields.
    let seq = state.entries.get(&id).map_or_else(
        || {
            let seq = state.next_seq;
            state.next_seq = state.next_seq.saturating_add(1);
            seq
        },
        |s| s.seq,
    );
    state.entries.insert(
        id.clone(),
        StoredMemoryEntry {
            entry: entry.clone(),
            normalized_text: norm,
            confidence_anchor: Some(entry.confidence),
            seq,
        },
    );
    refresh_entity_links(state, &id, &entry.tags, &entry.text);
    Ok(id)
}

fn apply_supersession_inner(state: &mut MemoryDbState, new_id: &str, old_id: &str) -> Result<()> {
    if new_id == old_id {
        return Err(PrimeCortexError::InvalidInput(
            "memory entry cannot supersede itself".into(),
        ));
    }
    let Some(new_entry) = state.entries.get(new_id) else {
        return Err(PrimeCortexError::NotFound(format!(
            "memory entry not found: {new_id}"
        )));
    };
    let until = new_entry
        .entry
        .valid_from
        .unwrap_or(new_entry.entry.created_at);
    let Some(old_entry) = state.entries.get_mut(old_id) else {
        return Err(PrimeCortexError::NotFound(format!(
            "memory entry not found: {old_id}"
        )));
    };
    let now = chrono::Utc::now().timestamp();
    old_entry.entry.valid_until = Some(until);
    old_entry.entry.expired_at = Some(now);
    Ok(())
}

fn decay_stale_inner(
    state: &mut MemoryDbState,
    now: i64,
    half_life_secs: i64,
    min_age_secs: i64,
    floor: f32,
) -> usize {
    let threshold = now - min_age_secs;
    let mut changed = 0usize;
    for stored in state.entries.values_mut() {
        if stored.entry.last_used_at >= threshold {
            continue;
        }
        let factor =
            crate::rank::decay_factor(now - stored.entry.last_used_at, half_life_secs, floor);
        if factor >= 0.999 {
            continue;
        }
        let anchor = stored.confidence_anchor.unwrap_or(stored.entry.confidence);
        let next = (anchor * factor).clamp(0.0, 1.0);
        if (next - stored.entry.confidence).abs() < 1e-12 {
            continue; // already at the absolute value for this `now`
        }
        stored.entry.confidence = next;
        stored.confidence_anchor = Some(anchor);
        changed += 1;
    }
    changed
}

/// Whether `entry_tags` mark the entry as an ExpeL experience-pool
/// trajectory (tagged [`POOL_SUCCESS_TAG`] / [`POOL_FAILURE_TAG`]).
/// Pool trajectories are raw run logs for insight extraction — they
/// must not pollute ordinary recall (see [`entry_visible_in_recall`]).
fn entry_is_pool(tags: &[String]) -> bool {
    tags.iter().any(|t| {
        t.eq_ignore_ascii_case(POOL_SUCCESS_TAG) || t.eq_ignore_ascii_case(POOL_FAILURE_TAG)
    })
}

/// Whether a recall query explicitly asks for pool trajectories: any
/// `expel:`-prefixed filter tag (the pool tags themselves or an
/// `expel:<task>` scope) makes pool entries admissible — they still
/// have to pass the normal any-of tag filter.
fn query_allows_pool(query_tags: &[String]) -> bool {
    query_tags
        .iter()
        .any(|t| t.to_lowercase().starts_with("expel:"))
}

/// Default-recall visibility: pool trajectories stay out of
/// `recall`/`recall_scored` unless the query explicitly filters by an
/// `expel:` tag. Insights (`kind=insight`, never pool-tagged by the
/// ExpeL helpers) are unaffected and stay visible.
fn entry_visible_in_recall(entry_tags: &[String], query_tags: &[String]) -> bool {
    !entry_is_pool(entry_tags) || query_allows_pool(query_tags)
}

/// The old engine's in-query pre-filter (tag any-of + pool exclusion
/// + bi-temporal as-of), as a plain predicate.
///
/// Applied *before* the candidate cap, so the cap only ever cuts
/// already-filtered rows; the same checks remain the authoritative
/// post-filter.
fn entry_passes_filters(entry: &MemoryEntry, query_tags: &[String], as_of: Option<i64>) -> bool {
    passes_tag_filter(&entry.tags, query_tags)
        && entry_visible_in_recall(&entry.tags, query_tags)
        && as_of.is_none_or(|t| entry.is_valid_at(t))
}

/// Cosine of `entry` against the query's vector, when both exist and the
/// dimensions match; `None` otherwise (the vector term then scores 0.0
/// and the entry is never a vector-only hit).
fn entry_cosine(entry: &MemoryEntry, query: &RecallQuery) -> Option<f32> {
    let embed = entry.embedding.as_ref()?;
    let query_vector = query.query_vector.as_ref()?;
    if embed.is_empty() || embed.len() != query_vector.len() {
        return None;
    }
    Some(cosine_similarity(embed, query_vector))
}

/// Entry ids of `scored` ranked by one score-part accessor, descending
/// (ties: id ascending, so fusion input is deterministic).
fn rank_ids_by(
    scored: &[ScoredEntry<MemoryEntry>],
    key: fn(&crate::rank::ScoreParts) -> f32,
) -> Vec<String> {
    let mut ids: Vec<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    let part: HashMap<String, f32> = scored
        .iter()
        .map(|s| (s.entry.id.to_string(), key(&s.score)))
        .collect();
    ids.sort_by(|a, b| {
        part.get(b)
            .copied()
            .unwrap_or(0.0)
            .partial_cmp(&part.get(a).copied().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    ids
}

/// Replace each candidate's total with its normalised RRF score
/// (best fused candidate = 1.0) over the total/text/recency rankings —
/// plus the vector ranking when any candidate carries vector signal.
/// Other score parts are left untouched for inspection.
fn apply_rrf_fusion(scored: &mut [ScoredEntry<MemoryEntry>]) {
    if scored.len() < 2 {
        return;
    }
    let by_total = rank_ids_by(scored, |p| p.total);
    let by_text = rank_ids_by(scored, |p| p.text);
    let by_recency = rank_ids_by(scored, |p| p.recency);
    let by_vector = rank_ids_by(scored, |p| p.vector);
    let mut rankings: Vec<&[String]> = vec![&by_total, &by_text, &by_recency];
    if scored.iter().any(|s| s.score.vector > 0.0) {
        rankings.push(&by_vector);
    }
    let fused = rrf_fuse(&rankings, 60.0);
    let Some(best) = fused.first().map(|(_, score)| *score) else {
        return;
    };
    if best <= 0.0 {
        return;
    }
    let fused_map: HashMap<String, f64> = fused.into_iter().collect();
    for hit in scored.iter_mut() {
        let score = fused_map
            .get(&hit.entry.id.to_string())
            .copied()
            .unwrap_or(0.0);
        hit.score.total = ((score / best) as f32).clamp(0.0, 1.0);
    }
}

// ---------------------------------------------------------------------
// Pure-Rust BM25 over the in-memory corpus.
//
// Tokenization mirrors ranking's `normalize_text` (lowercase, split on
// non-alphanumerics) — the same tokens FTS5's unicode61 tokenizer
// produced for the entry texts. A quoted query term in the match
// expression (`fts_match_query` output) is a phrase: consecutive entry
// tokens only. Unquoted terms (never produced by `fts_match_query`
// today, handled for completeness) match any single token.
// ---------------------------------------------------------------------

/// Query terms parsed from an `fts_match_query` expression: each term
/// is a token list where consecutive tokens form a phrase. `None` means
/// an effectively-empty query (the caller falls back to recency listing).
fn query_terms(query: &str) -> Option<Vec<Vec<String>>> {
    let expr = fts_match_query(query)?;
    let mut out: Vec<Vec<String>> = Vec::new();
    for chunk in expr.split(" OR ") {
        let inner = chunk.trim().trim_matches('"');
        let tokens: Vec<String> = inner
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|t| t.to_lowercase())
            .collect();
        if !tokens.is_empty() {
            out.push(tokens);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn entry_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether `tokens` contains `term` (a single token, or a phrase of
/// consecutive tokens).
fn term_matches(tokens: &[String], term: &[String]) -> bool {
    if term.is_empty() || term.len() > tokens.len() {
        return false;
    }
    if term.len() == 1 {
        return tokens.iter().any(|t| t == &term[0]);
    }
    tokens.windows(term.len()).any(|w| w == term)
}

/// BM25 term-frequency contribution of one matched query term against
/// one document (Okapi BM25, `k1 = 1.2`, `b = 0.75` — the FTS5
/// defaults). For phrases the term frequency counts phrase occurrences
/// (the FTS5 phrase model).
fn bm25_tf(tf: usize, doc_len: usize, avgdl: f64) -> f64 {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    if tf == 0 || doc_len == 0 {
        return 0.0;
    }
    let dl = doc_len as f64;
    let norm = 1.0 - B + B * (dl / avgdl.max(1.0));
    (tf as f64) * (K1 + 1.0) / (tf as f64 + K1 * norm)
}

/// Occurrences of `term` (single token or phrase) in `tokens`.
fn term_count(tokens: &[String], term: &[String]) -> usize {
    if term.is_empty() || term.len() > tokens.len() {
        return 0;
    }
    if term.len() == 1 {
        return tokens.iter().filter(|t| *t == &term[0]).count();
    }
    tokens.windows(term.len()).filter(|w| *w == term).count()
}

/// BM25 seed fetch for a non-empty query: filter first (tags/pool/as-of
/// before the cap, so hits beyond the newest/best 500 still surface),
/// score every surviving matching row, order by raw bm25 ascending
/// (most negative = best, the FTS5 sign convention `normalize_bm25`
/// expects), cap, then hybrid-score.
fn bm25_seeds(
    state: &MemoryDbState,
    query: &RecallQuery,
    as_of: Option<i64>,
    terms: &[Vec<String>],
    cap: usize,
) -> Vec<ScoredEntry<MemoryEntry>> {
    // Tokenize once per entry (corpus statistics + matching share it).
    let filtered: Vec<&StoredMemoryEntry> = state
        .entries
        .values()
        .filter(|s| entry_passes_filters(&s.entry, &query.tags, as_of))
        .collect();
    let tokenized: Vec<Vec<String>> = filtered
        .iter()
        .map(|s| entry_tokens(&s.entry.text))
        .collect();
    let n_docs = tokenized.len().max(1) as f64;
    let avgdl = if filtered.is_empty() {
        1.0
    } else {
        tokenized.iter().map(|t| t.len()).sum::<usize>() as f64 / n_docs
    };
    // Document frequency per query term over the filtered corpus.
    let idf: Vec<f64> = terms
        .iter()
        .map(|term| {
            let df = tokenized
                .iter()
                .filter(|tokens| term_matches(tokens, term))
                .count() as f64;
            // Okapi idf (`ln(1 + (N - df + 0.5) / (df + 0.5))`), strictly
            // positive so more-negative-is-better keeps holding.
            (1.0 + (n_docs - df + 0.5) / (df + 0.5)).ln()
        })
        .collect();
    let mut raw: Vec<(MemoryEntry, f64)> = Vec::new();
    for (stored, tokens) in filtered.iter().zip(tokenized.iter()) {
        let mut bm = 0.0f64;
        let mut any = false;
        for (idx, term) in terms.iter().enumerate() {
            let tf = term_count(tokens, term);
            if tf > 0 {
                any = true;
                bm -= idf[idx] * bm25_tf(tf, tokens.len(), avgdl);
            }
        }
        if any {
            raw.push((stored.entry.clone(), bm));
        }
    }
    // FTS5 order: bm25 ascending; ties break by rowid (insertion seq).
    let seq_of: HashMap<String, u64> = filtered
        .iter()
        .map(|s| (s.entry.id.to_string(), s.seq))
        .collect();
    raw.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                seq_of
                    .get(&a.0.id.to_string())
                    .copied()
                    .unwrap_or(0)
                    .cmp(&seq_of.get(&b.0.id.to_string()).copied().unwrap_or(0))
            })
    });
    raw.truncate(cap);
    let raw_bms: Vec<f64> = raw.iter().map(|(_, b)| *b).collect();
    let rels = if query.weights.sigmoid_bm25 {
        let terms_count = query.query.split_whitespace().count();
        normalize_bm25_sigmoid(&raw_bms, terms_count)
    } else {
        normalize_bm25(&raw_bms)
    };
    raw.into_iter()
        .zip(rels)
        .map(|((entry, bm), rel)| {
            let cosine = entry_cosine(&entry, query);
            let score = score_hit_with_vector(
                rel,
                entry.confidence,
                entry.last_used_at,
                tag_overlap(&entry.tags, &query.tags),
                query,
                cosine,
            );
            ScoredEntry {
                entry,
                score,
                bm25: Some(bm),
                cosine,
            }
        })
        .collect()
}

/// Fill the entity/utility score parts for the current candidates and
/// recompute totals:
///
/// - Utility: every candidate's `q_utility` (neutral `0.5` when
///   unscored) becomes its utility part.
/// - Entity boost: only candidates that already passed a floor of
///   this recall — a text hit (`bm25` present) or a vector hit at or
///   above [`VECTOR_FLOOR`] cosine — may be lifted by a query-entity
///   link (Mem0-style: entity resemblance must never surface an
///   entry that neither text nor vector matched). `n_linked` for the
///   [`entity_boost`] denominator is the entry's total link count.
fn apply_entity_and_utility(
    state: &MemoryDbState,
    query: &RecallQuery,
    scored: &mut [ScoredEntry<MemoryEntry>],
) {
    let query_entities = if query.weights.entity > 0.0 {
        extract_query_entities(&query.query)
    } else {
        Vec::new()
    };
    let mut links_by_entry: HashMap<String, Vec<(String, f32)>> = HashMap::new();
    if !query_entities.is_empty() {
        for link in &state.entity_links {
            links_by_entry
                .entry(link.entry_id.clone())
                .or_default()
                .push((link.entity_tag.clone(), link.weight()));
        }
    }
    for hit in scored.iter_mut() {
        let empty: Vec<(String, f32)> = Vec::new();
        let links = links_by_entry
            .get(&hit.entry.id.to_string())
            .unwrap_or(&empty);
        let floor_passed = hit.bm25.is_some() || hit.cosine.is_some_and(|c| c >= VECTOR_FLOOR);
        let boost = if floor_passed && !query_entities.is_empty() {
            let m = entity_match_weight(links, &query_entities);
            entity_boost(m, links.len())
        } else {
            0.0
        };
        hit.score = rescore_with_entity_utility(
            hit.score,
            boost,
            hit.entry.effective_q_utility(),
            &query.weights,
        );
    }
}

/// 1-hop graph expansion + contradiction decay over an already scored
/// candidate set (seeds).
///
/// - Seeds keep their scores except for contradiction decay (below).
/// - Every 1-hop neighbour of a seed that passes the tag filter joins
///   the candidate set with `graph = max_edge_weight × best-seed text
///   relevance` and `text = 0.0` (same convention as vector-only hits).
///   Neighbours already present get the graph bonus added to their
///   `parts.graph` (max, not sum).
/// - Contradiction decay: for each candidate, count *newer* entries
///   (by `last_used_at`, tie-break `created_at`) with opposite polarity
///   and ≥2 shared content tokens (see
///   [`crate::rank::texts_contradict`], honestly a heuristic). The
///   candidate's effective confidence is multiplied by
///   [`contradiction_decay_factor`] in the score (the stored row is
///   untouched). The pool is the query-filtered store (capped, same
///   tag/pool/as-of filter as the seeds), not just the seeds, so an
///   older fact decays even when its contradictor did not match the
///   query text.
/// - No edges + no contradictors => every score unchanged
///   (bit-stable): `graph` stays 0.0 and confidence is re-scored with
///   factor 1.0, which reproduces the original float exactly for the
///   terms that were already there.
fn apply_graph_and_contradictions(
    state: &MemoryDbState,
    query: &RecallQuery,
    as_of: Option<i64>,
    scored: &mut Vec<ScoredEntry<MemoryEntry>>,
) {
    if scored.is_empty() {
        return;
    }
    // --- contradiction decay over the store (bounded) ---
    // The pool obeys the same pre-filter as the seeds (tags, pool
    // exclusion, as-of) before its cap, so entries from outside the
    // query's scope cannot decay its candidates.
    let mut pool: Vec<MemoryEntry> = {
        let mut rows: Vec<&StoredMemoryEntry> = state
            .entries
            .values()
            .filter(|s| entry_passes_filters(&s.entry, &query.tags, as_of))
            .collect();
        rows.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        rows.truncate(CANDIDATE_CAP);
        rows.into_iter().map(|s| s.entry.clone()).collect()
    };
    pool.sort_by_key(|a| std::cmp::Reverse(a.last_used_at));
    let decay_for = |entry: &MemoryEntry| -> f32 {
        let mut contradictors = 0usize;
        for other in &pool {
            if other.id == entry.id {
                continue;
            }
            let newer = other.last_used_at > entry.last_used_at
                || (other.last_used_at == entry.last_used_at
                    && other.created_at > entry.created_at);
            if newer && texts_contradict(&entry.text, &other.text) {
                contradictors += 1;
            }
        }
        contradiction_decay_factor(contradictors)
    };
    for hit in scored.iter_mut() {
        let factor = decay_for(&hit.entry);
        if factor < 1.0 {
            hit.score = rescore_with_graph(
                hit.score,
                hit.score.graph,
                hit.score.confidence * factor,
                &query.weights,
            );
        }
    }

    // --- 1-hop neighbours of the seeds ---
    let seed_relevance: HashMap<String, f32> = scored
        .iter()
        .map(|s| (s.entry.id.to_string(), s.score.text.max(s.score.total)))
        .collect();
    let mut bonuses: HashMap<String, f32> = HashMap::new();
    for rel in &state.relations {
        let weight = rel.weight();
        let bonus = |relevance: f32| weight.clamp(0.0, 1.0) * relevance;
        if let Some(relevance) = seed_relevance.get(&rel.entry_id) {
            let slot = bonuses.entry(rel.target_id.clone()).or_insert(0.0);
            let b = bonus(*relevance);
            if b > *slot {
                *slot = b;
            }
        }
        if let Some(relevance) = seed_relevance.get(&rel.target_id) {
            let slot = bonuses.entry(rel.entry_id.clone()).or_insert(0.0);
            let b = bonus(*relevance);
            if b > *slot {
                *slot = b;
            }
        }
    }
    if bonuses.is_empty() {
        return;
    }
    let present: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    for hit in scored.iter_mut() {
        let id = hit.entry.id.to_string();
        if let Some(bonus) = bonuses.get(&id).copied() {
            let merged = hit.score.graph.max(bonus);
            hit.score = rescore_with_graph(hit.score, merged, hit.score.confidence, &query.weights);
        }
    }
    for (neighbour_id, bonus) in bonuses {
        if present.contains(&neighbour_id) {
            continue;
        }
        let Some(stored) = state.entries.get(&neighbour_id) else {
            continue;
        };
        let entry = stored.entry.clone();
        if !passes_tag_filter(&entry.tags, &query.tags)
            || !entry_visible_in_recall(&entry.tags, &query.tags)
        {
            continue;
        }
        if as_of.is_some_and(|t| !entry.is_valid_at(t)) {
            continue;
        }
        let factor = decay_for(&entry);
        let effective = entry.confidence * factor;
        let mut score = score_hit_with_vector(
            0.0,
            effective,
            entry.last_used_at,
            tag_overlap(&entry.tags, &query.tags),
            query,
            None,
        );
        // Neighbours join after the entity/utility pass; carry their
        // learned utility so a positive utility weight still applies
        // (entity stays 0.0 — neighbours passed no text/vector floor).
        score.utility = entry.effective_q_utility();
        score = rescore_with_graph(score, bonus, effective, &query.weights);
        scored.push(ScoredEntry {
            entry,
            score,
            bm25: None,
            cosine: None,
        });
    }
}

/// Merge entries that text search did not return but whose embedding
/// cosine against the query vector clears [`VECTOR_FLOOR`]. Their text
/// term is 0.0 (no text match), so they rank below comparable text
/// hits but can still surface when the vocabulary differs from the
/// query.
fn merge_vector_only_hits(
    state: &MemoryDbState,
    query: &RecallQuery,
    as_of: Option<i64>,
    scored: &mut Vec<ScoredEntry<MemoryEntry>>,
) {
    let Some(query_vector) = &query.query_vector else {
        return;
    };
    let seen: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    for stored in state.entries.values() {
        let entry = &stored.entry;
        if seen.contains(&entry.id.to_string()) {
            continue;
        }
        if !entry_passes_filters(entry, &query.tags, as_of) {
            continue;
        }
        let Some(embed) = &entry.embedding else {
            continue;
        };
        if embed.is_empty() || embed.len() != query_vector.len() {
            continue;
        }
        let cosine = cosine_similarity(embed, query_vector);
        if cosine < VECTOR_FLOOR {
            continue;
        }
        let score = score_hit_with_vector(
            0.0,
            entry.confidence,
            entry.last_used_at,
            tag_overlap(&entry.tags, &query.tags),
            query,
            Some(cosine),
        );
        scored.push(ScoredEntry {
            entry: entry.clone(),
            score,
            bm25: None,
            cosine: Some(cosine),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rank::RankWeights;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn filler_store() -> MemoryStore {
        // Filler rows give BM25 a sane IDF so text relevance differentiates.
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    #[test]
    fn upsert_then_text_recall_still_works() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Lesson,
                "always run cargo clippy before committing",
            ))
            .expect("upsert");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Fact,
                "the workspace uses edition 2024",
            ))
            .expect("upsert");
        assert_eq!(store.len().expect("len"), 2);
        let hits = store.recall("clippy", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("clippy"));
    }

    #[test]
    fn reinforce_raises_confidence() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = MemoryEntry::new(MemoryKind::Fact, "ephemeral");
        e.confidence = 0.5;
        let id = e.id.to_string();
        store.upsert(&e).expect("upsert");
        store.reinforce(&id).expect("reinforce");
        let hits = store.recall("", 5).expect("recall");
        assert!(hits[0].confidence > 0.5);
    }

    #[test]
    fn hybrid_ranking_prefers_relevant_fresh_confident() {
        let store = filler_store();
        // Strong text match (all three query terms), fresh, confident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        // Weak text match (one term), equally fresh/confident.
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        // Strong text match but stale and unconfident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert_eq!(hits[2].entry.confidence, 0.1);
        assert!(hits[0].score.total > hits[1].score.total);
        assert!(hits[1].score.total > hits[2].score.total);
        assert!(hits[0].score.text >= hits[1].score.text);
        assert!(hits[0].score.recency > hits[2].score.recency);
    }

    #[test]
    fn weights_can_make_recency_decide() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW - 180 * DAY,
            ))
            .expect("old strong");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("fresh weak");
        // Text term disabled: freshness alone must flip the order.
        let mut query = RecallQuery::at("database migration rollback", NOW);
        query.weights = RankWeights {
            text: 0.0,
            recency: 1.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.0,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
        };
        let hits = store.recall_scored(&query, 2).expect("recall");
        assert_eq!(hits[0].entry.text, "database");
    }

    #[test]
    fn tag_filter_excludes_non_matching() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy uses blue green", 0.9, NOW);
        a.tags = vec!["project:example".into()];
        let mut b = entry(MemoryKind::Fact, "deploy checklist", 0.9, NOW);
        b.tags = vec!["project:other".into()];
        store.upsert(&a).expect("a");
        store.upsert(&b).expect("b");
        let mut query = RecallQuery::at("deploy", NOW);
        query.tags = vec!["project:example".into()];
        let hits = store.recall_scored(&query, 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.text, "deploy uses blue green");
        // Empty query + tag filter behaves the same way.
        let mut q2 = RecallQuery::at("", NOW);
        q2.tags = vec!["PROJECT:OTHER".into()];
        let hits2 = store.recall_scored(&q2, 5).expect("recall");
        assert_eq!(hits2.len(), 1);
    }

    #[test]
    fn dedup_merges_same_normalized_text_and_kind() {
        let store = MemoryStore::in_memory().expect("store");
        let first = entry(MemoryKind::Lesson, "Always run CLIPPY!", 0.5, NOW - DAY);
        let first_id = first.id.to_string();
        store.upsert(&first).expect("first");
        let mut dupe = entry(MemoryKind::Lesson, "always  run clippy", 0.6, NOW);
        dupe.tags = vec!["ci".into()];
        let kept = store.upsert(&dupe).expect("dupe");
        assert_eq!(kept, first_id, "merge must keep the surviving row id");
        assert_eq!(store.len().expect("len"), 1);
        let merged = store.get(&first_id).expect("get").expect("row");
        assert!(
            (merged.confidence - 0.68).abs() < 1e-6,
            "max(0.5,0.6)+0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW);
        assert_eq!(merged.tags, vec!["ci".to_owned()]);
        // Same text, different kind: NOT a duplicate.
        store
            .upsert(&entry(MemoryKind::Fact, "always run clippy", 0.5, NOW))
            .expect("other kind");
        assert_eq!(store.len().expect("len"), 2);
        // Text normalizing to empty never dedups.
        store
            .upsert(&entry(MemoryKind::Fact, "!!!", 0.5, NOW))
            .expect("bang1");
        store
            .upsert(&entry(MemoryKind::Fact, "???", 0.5, NOW))
            .expect("bang2");
        assert_eq!(store.len().expect("len"), 4);
    }

    #[test]
    fn decay_stale_lowers_old_confidence_only() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fresh fact", 0.8, NOW))
            .expect("fresh");
        store
            .upsert(&entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY))
            .expect("stale");
        let changed = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay");
        assert_eq!(changed, 1);
        let all = store.recall("", 5).expect("recall");
        let stale = all
            .iter()
            .find(|e| e.text == "stale fact")
            .expect("stale row");
        let fresh = all
            .iter()
            .find(|e| e.text == "fresh fact")
            .expect("fresh row");
        // 60 days at 30-day half-life -> factor 0.25 -> 0.8 * 0.25 = 0.2
        assert!(
            (stale.confidence - 0.2).abs() < 1e-5,
            "stale conf {}",
            stale.confidence
        );
        assert_eq!(fresh.confidence, 0.8);
    }

    #[test]
    fn relations_round_trip_and_filters() {
        let store = MemoryStore::in_memory().expect("store");
        let a = entry(MemoryKind::Fact, "alpha fact", 0.9, NOW);
        let b = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let c = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let (a_id, b_id, c_id) = (a.id.to_string(), b.id.to_string(), c.id.to_string());
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.7)
            .expect("rel1");
        store
            .add_relation(&a_id, RelationKind::Contradicts, &c_id, 0.3)
            .expect("rel2");
        store
            .add_relation(&c_id, RelationKind::Supersedes, &b_id, 0.9)
            .expect("rel3");
        // Re-adding replaces the weight.
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.8)
            .expect("rel1b");

        let out = store.relations_of(&a_id).expect("of");
        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .any(|r| r.relation == RelationKind::Supports && (r.weight - 0.8).abs() < 1e-6)
        );
        let incoming = store.relations_to(&b_id).expect("to");
        assert_eq!(incoming.len(), 2);
        let contra = store
            .relations_by_kind(RelationKind::Contradicts)
            .expect("by kind");
        assert_eq!(contra.len(), 1);
        assert_eq!(contra[0].target_id, c_id);
        // Self-edges and unknown endpoints are rejected.
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, &a_id, 0.5)
                .is_err()
        );
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, "nope", 0.5)
                .is_err()
        );
    }

    #[tokio::test]
    async fn backfill_persists_embeddings_and_second_run_is_noop() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking notes",
                0.9,
                NOW,
            ))
            .expect("b");
        let emb = FakeEmbedder::default();
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert_eq!(done, 2);
        let hits = store.recall("", 10).expect("recall");
        for h in &hits {
            let v = h.embedding.as_ref().expect("embedding persisted");
            assert_eq!(v.len(), 64);
        }
        // Idempotent: matching-dimension vectors are left alone.
        let again = store
            .backfill_embeddings(&emb)
            .await
            .expect("backfill again");
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn vector_recall_surfaces_semantic_hit_text_misses() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        let emb = FakeEmbedder::default();
        // Shares the query vocabulary (vector-close, but no exact query
        // term "rollback" for text search to match on its own).
        let hit_text = "database migration plan deployment checklist";
        store
            .upsert(&entry(MemoryKind::Fact, hit_text, 0.9, NOW))
            .expect("hit");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking travel music recipes",
                0.9,
                NOW,
            ))
            .expect("far");
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert!(done >= 2);

        // Text-only recall for "rollback" finds nothing (no entry contains it).
        let text_only = store.recall("rollback", 10).expect("text recall");
        assert!(text_only.is_empty(), "text alone must miss: {text_only:?}");

        // With a query vector, the vocabulary-close entry surfaces.
        let qv = emb.embed("database migration rollback").await.expect("qv");
        let mut query = RecallQuery::at("rollback", NOW).with_query_vector(qv);
        query.weights.vector = 0.5;
        let hits = store.recall_scored(&query, 10).expect("hybrid recall");
        assert!(
            hits.iter().any(|h| h.entry.text == hit_text),
            "vector hit must surface: {:?}",
            hits.iter().map(|h| &h.entry.text).collect::<Vec<_>>()
        );
        let hit = hits
            .iter()
            .find(|h| h.entry.text == hit_text)
            .expect("hit present");
        assert!(hit.cosine.expect("cosine present") > 0.3);
        assert!(
            hit.score.vector > 0.5,
            "vector term mapped: {}",
            hit.score.vector
        );

        // Same query with vector weight 0.0 stays pure text: no hit.
        let mut text_only_q = RecallQuery::at("rollback", NOW);
        text_only_q.weights.vector = 0.0;
        let hits = store.recall_scored(&text_only_q, 10).expect("text only");
        assert!(hits.is_empty(), "vector weight 0 must keep pure text");
    }

    #[tokio::test]
    async fn without_query_vector_recall_is_unchanged_text() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        let emb = FakeEmbedder::default();
        store.backfill_embeddings(&emb).await.expect("backfill");
        // No query vector: embeddings present but ignored — same order
        // as the text hybrid (fresh strong hit first).
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert!(hits.iter().all(|h| h.cosine.is_none()));
        assert!(hits.iter().all(|h| h.score.vector == 0.0));
    }

    #[test]
    fn temp_file_store_persists_and_reopens() {
        let dir = std::env::temp_dir().join(format!("pc-learn-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            store
                .upsert(&entry(MemoryKind::Lesson, "persist across opens", 0.7, NOW))
                .expect("upsert");
        }
        {
            // Reopen: loading must be lossless.
            let store = MemoryStore::open(&path).expect("reopen");
            assert_eq!(store.len().expect("len"), 1);
            let hits = store.recall("persist", 5).expect("recall");
            assert_eq!(hits.len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pin: a same-id replace must not leave ghost terms behind — the
    /// old text simply stops matching (the index is derived from the
    /// stored text at recall time, so this holds by construction).
    #[test]
    fn same_id_upsert_replaces_text_without_ghost_terms() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "alpha beta sharedterm", 0.9, NOW);
        let id = e.id.to_string();
        store.upsert(&e).expect("first insert");
        e.text = "gamma delta sharedterm".to_owned();
        store.upsert(&e).expect("same-id replace");
        assert_eq!(store.len().expect("len"), 1);
        let hits = store.recall("gamma", 5).expect("recall new term");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("gamma"));
        // Recalling the OLD term simply finds nothing.
        let old = store
            .recall("beta", 5)
            .expect("recall old term must not error");
        assert!(old.is_empty(), "old term gone after replace: {old:?}");
        let shared = store
            .recall("sharedterm", 5)
            .expect("recall shared term must not error");
        assert_eq!(shared.len(), 1);
        // A second rotation stays clean too.
        let mut e2 = store.get(&id).expect("get").expect("row");
        e2.text = "epsilon zeta sharedterm".to_owned();
        store.upsert(&e2).expect("second same-id replace");
        assert_eq!(store.recall("epsilon", 5).expect("epsilon").len(), 1);
        assert!(store.recall("gamma", 5).expect("gamma gone").is_empty());
        assert_eq!(
            store.recall("sharedterm", 5).expect("shared again").len(),
            1
        );
        assert_eq!(store.len().expect("len"), 1);
    }

    /// Pin: the runtime dedup merge must re-point the retired row's
    /// relations at the survivor (no dangling edges) and merge the
    /// counts instead of silently dropping the incoming side.
    #[test]
    fn dedup_merge_repoints_relations_and_merges_counts() {
        let store = MemoryStore::in_memory().expect("store");
        let mut survivor = entry(MemoryKind::Fact, "alpha fact", 0.5, NOW - DAY);
        survivor.tags = vec!["keep".to_owned()];
        survivor.importance = Some(3);
        survivor.insight_count = Some(2);
        let survivor_id = survivor.id.to_string();
        store.upsert(&survivor).expect("survivor");
        let mut stray = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let stray_id = stray.id.to_string();
        store.upsert(&stray).expect("stray row");
        let x = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        let x_id = x.id.to_string();
        let y = entry(MemoryKind::Fact, "delta fact", 0.9, NOW);
        let y_id = y.id.to_string();
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");
        // Edges of the stray row (and a colliding survivor edge).
        store
            .add_relation(&stray_id, RelationKind::Supports, &x_id, 0.9)
            .expect("stray->x");
        store
            .add_relation(&survivor_id, RelationKind::Supports, &x_id, 0.3)
            .expect("survivor->x");
        store
            .add_relation(&y_id, RelationKind::Extends, &stray_id, 0.6)
            .expect("y->stray");
        store
            .add_relation(&stray_id, RelationKind::Supports, &survivor_id, 0.8)
            .expect("stray->survivor (becomes self-edge, dropped)");

        // Re-upsert the stray's id with the survivor's normalized text:
        // this is the merge path.
        stray.text = "ALPHA fact!!".to_owned();
        stray.confidence = 0.7;
        stray.tags = vec!["plus".to_owned()];
        stray.importance = Some(7);
        stray.insight_count = Some(4);
        let kept = store.upsert(&stray).expect("merge upsert");
        assert_eq!(kept, survivor_id);
        assert!(store.get(&stray_id).expect("get stray").is_none());
        assert!(store.relations_of(&stray_id).expect("of stray").is_empty());
        assert!(store.relations_to(&stray_id).expect("to stray").is_empty());

        let merged = store.get(&survivor_id).expect("get").expect("survivor");
        assert_eq!(merged.importance, Some(7), "importance = max(3, 7)");
        assert_eq!(merged.insight_count, Some(6), "insight_count = 2 + 4");
        assert!(
            (merged.confidence - 0.78).abs() < 1e-6,
            "max(0.5, 0.7) + 0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW, "last_used_at = max");
        assert_eq!(merged.created_at, survivor.created_at, "created_at = min");
        assert!(merged.tags.iter().any(|t| t == "keep"));
        assert!(merged.tags.iter().any(|t| t == "plus"));

        let out = store.relations_of(&survivor_id).expect("of survivor");
        assert_eq!(out.len(), 1, "no self-edge, one survivor edge: {out:?}");
        assert_eq!(out[0].relation, RelationKind::Supports);
        assert_eq!(out[0].target_id, x_id);
        assert!(
            (out[0].weight - 0.9).abs() < 1e-6,
            "collision keeps max weight"
        );
        let incoming = store.relations_to(&survivor_id).expect("to survivor");
        assert_eq!(incoming.len(), 1, "y->stray re-pointed: {incoming:?}");
        assert_eq!(incoming[0].entry_id, y_id);
        assert_eq!(incoming[0].relation, RelationKind::Extends);
    }

    /// Pin: `decay_stale` is absolute (anchor-based), so repeated calls
    /// with the same evidence are idempotent instead of compounding
    /// (0.8 -> 0.2 -> 0.05 -> 0.0125).
    #[test]
    fn decay_stale_is_absolute_and_idempotent() {
        let store = MemoryStore::in_memory().expect("store");
        let stale = entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY);
        let stale_id = stale.id.to_string();
        store.upsert(&stale).expect("stale");
        let fresh = entry(MemoryKind::Fact, "fresh fact", 0.8, NOW);
        let fresh_id = fresh.id.to_string();
        store.upsert(&fresh).expect("fresh");

        let first = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay 1");
        assert_eq!(first, 1);
        let conf = |s: &MemoryStore| s.get(&stale_id).expect("get").expect("row").confidence;
        assert!((conf(&store) - 0.2).abs() < 1e-5, "0.8 * 0.25");
        for _ in 0..2 {
            let again = store
                .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
                .expect("decay again");
            assert_eq!(again, 0, "same evidence must be a no-op");
            assert!((conf(&store) - 0.2).abs() < 1e-5, "no compounding");
        }
        // Later instant: absolute from the anchor (90 d -> factor 0.125
        // -> 0.1), not compounded off the already-decayed 0.2. The
        // formerly fresh entry is now 30 d old (factor 0.5 -> 0.4),
        // so both rows change exactly once.
        let later = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later");
        assert_eq!(later, 2);
        assert!((conf(&store) - 0.1).abs() < 1e-5, "anchor 0.8 * 0.125");
        let fresh_conf = store
            .get(&fresh_id)
            .expect("get fresh")
            .expect("fresh row")
            .confidence;
        assert!((fresh_conf - 0.4).abs() < 1e-5, "fresh anchor 0.8 * 0.5");
        let later_again = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later again");
        assert_eq!(later_again, 0);
        // Reinforce revalidates from the anchor: 0.8 + 0.05.
        store.reinforce(&stale_id).expect("reinforce");
        assert!(
            (conf(&store) - 0.85).abs() < 1e-6,
            "anchor-based reinforce: {}",
            conf(&store)
        );
    }

    /// Pin (empty-query/tag path): the candidate cap must apply AFTER
    /// the tag filter, so a tagged entry older than the newest 500 rows
    /// is still found.
    #[test]
    fn tag_filter_applies_before_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let mut target = entry(
            MemoryKind::Fact,
            "rare tagged target",
            0.9,
            NOW - 1000 * DAY,
        );
        target.tags = vec!["target:big".to_owned()];
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let mut f = entry(
                MemoryKind::Fact,
                format!("filler number {i} common words").as_str(),
                0.5,
                NOW - i64::from(i) * 60,
            );
            f.tags = vec!["filler".to_owned()];
            store.upsert(&f).expect("filler");
        }
        let mut q = RecallQuery::at("", NOW);
        q.tags = vec!["target:big".to_owned()];
        let hits = store.recall_scored(&q, 10).expect("tagged recall");
        assert_eq!(hits.len(), 1, "target beyond the 500 cap must surface");
        assert_eq!(hits[0].entry.id.to_string(), target_id);
    }

    /// Crosscheck: ExpeL pool trajectories stay out of default recall,
    /// surface only with an explicit `expel:` tag filter, and insights
    /// / ordinary facts remain visible.
    #[test]
    fn pool_trajectories_excluded_from_default_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let success_id =
            crate::expel::pool_add(&store, "fix-flaky", "reproduced race then fixed", true)
                .expect("pool success");
        let failure_id = crate::expel::pool_add(
            &store,
            "fix-flaky",
            "patched blindly without reproducing",
            false,
        )
        .expect("pool failure");
        let insight_id = crate::expel::apply_insight_op(
            &store,
            None,
            crate::expel::InsightOp::Add {
                text: "always reproduce races first".to_owned(),
            },
        )
        .expect("insight add")
        .expect("insight id");
        let fact = entry(MemoryKind::Fact, "ordinary kitchen fact", 0.9, NOW);
        let fact_id = fact.id.to_string();
        store.upsert(&fact).expect("fact");

        let default_q = RecallQuery::at("", NOW);
        let default_hits = store
            .recall_scored(&default_q, 100)
            .expect("default recall");
        let default_ids: Vec<String> = default_hits
            .iter()
            .map(|h| h.entry.id.to_string())
            .collect();
        assert!(
            !default_ids.contains(&success_id),
            "pool success hidden: {default_ids:?}"
        );
        assert!(!default_ids.contains(&failure_id), "pool failure hidden");
        assert!(default_ids.contains(&insight_id), "insight stays visible");
        assert!(
            default_ids.contains(&fact_id),
            "ordinary fact stays visible"
        );
        // Text path too: pool text terms must not surface by default.
        let text_hits = store.recall("reproduced race", 10).expect("text recall");
        assert!(
            !text_hits.iter().any(|h| h.id.to_string() == success_id),
            "pool hidden on text path: {text_hits:?}"
        );

        let mut tagged = RecallQuery::at("", NOW);
        tagged.tags = vec!["expel:success".to_owned()];
        let tagged_hits = store
            .recall_scored(&tagged, 10)
            .expect("expel-tagged recall");
        assert!(
            tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible with explicit expel: filter"
        );
        assert!(
            !tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == failure_id),
            "any-of tag filter still applies"
        );
        let mut task_q = RecallQuery::at("reproduced", NOW);
        task_q.tags = vec!["expel:fix-flaky".to_owned()];
        let task_hits = store.recall_scored(&task_q, 10).expect("task recall");
        assert!(
            task_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible via expel:<task> filter: {task_hits:?}"
        );
    }

    #[test]
    fn open_persists_pcmem01_header_and_reopens_cleanly() {
        let dir = std::env::temp_dir().join(format!("pc-pcmem01-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            store
                .upsert(&entry(MemoryKind::Fact, "header check fact", 0.9, NOW))
                .expect("upsert");
            let bytes = std::fs::read(&path).expect("read file");
            assert!(bytes.starts_with(b"PCMEM01\n"), "pure-Rust file header");
        }
        {
            let store = MemoryStore::open(&path).expect("reopen");
            assert_eq!(store.len().expect("len"), 1);
            assert_eq!(store.recall("header", 5).expect("recall").len(), 1);
        }
        // `:memory:` stays ephemeral and never writes a file.
        let mem = MemoryStore::in_memory().expect("in_memory");
        assert!(mem.is_empty().expect("empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod graph_recall_tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn filler_store() -> MemoryStore {
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn graph_entry(text: &str, conf: f32, used: i64, tags: &[&str]) -> MemoryEntry {
        let mut e = MemoryEntry::new(MemoryKind::Fact, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        e
    }

    #[test]
    fn edge_recall_lifts_neighbour_and_tag_filter_still_applies() {
        let store = MemoryStore::in_memory().expect("store");
        let seed = graph_entry("database migration rollback plan", 0.9, NOW, &[]);
        let neighbour = graph_entry("rollback runbook checklist", 0.9, NOW, &[]);
        let blocked = graph_entry("rollback secret notes", 0.9, NOW, &["other"]);
        for e in [&seed, &neighbour, &blocked] {
            store.upsert(e).expect("upsert");
        }
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &neighbour.id.to_string(),
                0.9,
            )
            .expect("edge neighbour");
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &blocked.id.to_string(),
                0.9,
            )
            .expect("edge blocked");

        // Baseline (graph disabled): neighbour may still match a query
        // term textually via OR; assert the graph term explicitly
        // instead of absence.
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_neighbour = base.iter().find(|h| h.entry.id == neighbour.id);
        if let Some(hit) = base_neighbour {
            assert_eq!(hit.score.graph, 0.0, "graph off => no graph term");
        }

        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 10).expect("graph recall");
        let lifted = hits
            .iter()
            .find(|h| h.entry.id == neighbour.id)
            .expect("1-hop neighbour must surface via edge");
        assert!(lifted.score.graph > 0.0, "graph bonus: {:?}", lifted.score);
        assert!(lifted.score.total > 0.0);

        // Tag filter still applies to expanded neighbours.
        let mut tagged = RecallQuery::at("database migration rollback", NOW);
        tagged.tags = vec!["missing-tag".to_owned()];
        let filtered = store.recall_scored(&tagged, 10).expect("tagged recall");
        assert!(
            filtered.is_empty(),
            "tag filter must exclude neighbours: {filtered:?}"
        );
    }

    #[test]
    fn contradiction_decay_lowers_older_entry_only() {
        let store = MemoryStore::in_memory().expect("store");
        let older = graph_entry("deploy uses blue green strategy", 0.9, NOW - 10 * DAY, &[]);
        let newer = graph_entry("deploy never uses blue green strategy", 0.9, NOW, &[]);
        // Same tokens minus the negator => opposite polarity, >=2 shared.
        store.upsert(&older).expect("older");
        store.upsert(&newer).expect("newer");

        let query = RecallQuery::at("deploy blue green", NOW);
        let hits = store.recall_scored(&query, 10).expect("recall");
        let old_hit = hits
            .iter()
            .find(|h| h.entry.id == older.id)
            .expect("older hit");
        let new_hit = hits
            .iter()
            .find(|h| h.entry.id == newer.id)
            .expect("newer hit");
        assert!(
            old_hit.score.confidence < 0.9,
            "older confidence must decay: {}",
            old_hit.score.confidence
        );
        assert_eq!(
            new_hit.score.confidence, 0.9,
            "newer entry is not decayed by the older one"
        );
        // Stored rows are untouched (decay is a ranking-time effect).
        let stored_old = store.get(&older.id.to_string()).expect("get").expect("row");
        assert_eq!(stored_old.confidence, 0.9);
    }

    #[test]
    fn without_edges_or_contradiction_ranking_is_bit_stable() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let baseline = store.recall_scored(&off, 3).expect("baseline");
        let on = RecallQuery::at("database migration rollback", NOW);
        let with_graph = store.recall_scored(&on, 3).expect("with graph default");
        assert_eq!(baseline.len(), with_graph.len());
        for (a, b) in baseline.iter().zip(with_graph.iter()) {
            assert_eq!(a.entry.id, b.entry.id);
            assert_eq!(
                a.score.total.to_bits(),
                b.score.total.to_bits(),
                "bit-stable totals"
            );
            assert_eq!(a.score.graph, 0.0);
            assert_eq!(b.score.graph, 0.0);
        }
    }

    #[test]
    fn polarity_heuristic_detects_negation() {
        assert_eq!(
            crate::rank::text_polarity("always deploy on friday"),
            Some(true)
        );
        assert_eq!(
            crate::rank::text_polarity("never deploy on friday"),
            Some(false)
        );
        assert_eq!(
            crate::rank::text_polarity("niemals freitags deployen"),
            Some(false)
        );
        assert!(crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy never uses blue green strategy"
        ));
        assert!(!crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy uses rolling strategy"
        ));
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn timed(text: &str, created: i64) -> MemoryEntry {
        let mut e = entry(MemoryKind::Fact, text, 0.9, created);
        e.created_at = created;
        e.last_used_at = created;
        e
    }

    fn ids(entries: &[MemoryEntry]) -> Vec<String> {
        entries.iter().map(|e| e.id.to_string()).collect()
    }

    fn write_state_file(path: &Path, state: &MemoryDbState) {
        let mut bytes = FILE_HEADER.to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(state).expect("serialize state"));
        std::fs::write(path, bytes).expect("write state file");
    }

    #[test]
    fn legacy_sqlite_file_is_backed_up_and_store_starts_clean() {
        let dir = std::env::temp_dir().join(format!("pc-legacy-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut legacy = b"SQLite format 3\0".to_vec();
        legacy.extend_from_slice(b" ... rest of an old-format file ...");
        std::fs::write(&path, &legacy).expect("write legacy file");
        let store = MemoryStore::open(&path).expect("open over legacy file");
        assert_eq!(store.len().expect("len"), 0, "foreign file starts clean");
        let bak = backup_path(&path);
        assert!(bak.exists(), "legacy bytes preserved at {}", bak.display());
        assert_eq!(std::fs::read(&bak).expect("read bak"), legacy);
        // And the fresh store is fully writable + persistent.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "fresh fact after backup",
                0.9,
                NOW,
            ))
            .expect("upsert");
        drop(store);
        let store = MemoryStore::open(&path).expect("reopen");
        assert_eq!(store.len().expect("len"), 1);
        assert_eq!(store.recall("fresh", 5).expect("recall").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn as_of_recall_filters_both_temporal_axes() {
        let store = MemoryStore::in_memory().expect("store");
        let mut past = timed("temporal past fact", NOW - 20 * DAY);
        past.valid_from = Some(NOW - 10 * DAY);
        past.valid_until = Some(NOW + 10 * DAY);
        let mut future = timed("temporal future fact", NOW - 20 * DAY);
        future.valid_from = Some(NOW + 10 * DAY);
        let mut expired = timed("temporal expired fact", NOW - 20 * DAY);
        expired.expired_at = Some(NOW - 5 * DAY);
        for e in [&past, &future, &expired] {
            store.upsert(e).expect("upsert");
        }
        let (past_id, future_id, expired_id) = (
            past.id.to_string(),
            future.id.to_string(),
            expired.id.to_string(),
        );
        // At NOW: past valid, future not yet valid, expired already closed.
        let now_ids = ids(&store.recall_as_of("temporal", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&past_id), "{now_ids:?}");
        assert!(!now_ids.contains(&future_id), "{now_ids:?}");
        assert!(!now_ids.contains(&expired_id), "{now_ids:?}");
        // In the past (before past.valid_from, before future.valid_from,
        // after expired.created): only the then-current row shows.
        let then_ids = ids(&store
            .recall_as_of("temporal", 10, NOW - 15 * DAY)
            .expect("as_of past"));
        assert!(then_ids.contains(&expired_id), "{then_ids:?}");
        assert!(!then_ids.contains(&past_id), "{then_ids:?}");
        assert!(!then_ids.contains(&future_id), "{then_ids:?}");
        // After past.valid_until it drops out; future has begun.
        let later_ids = ids(&store
            .recall_as_of("temporal", 10, NOW + 20 * DAY)
            .expect("as_of later"));
        assert!(later_ids.contains(&future_id), "{later_ids:?}");
        assert!(!later_ids.contains(&past_id), "{later_ids:?}");
        // Plain recall() is the unfiltered current view: all three.
        let current_ids = ids(&store.recall("temporal", 10).expect("recall"));
        assert!(current_ids.contains(&past_id), "{current_ids:?}");
        assert!(current_ids.contains(&future_id), "{current_ids:?}");
        assert!(current_ids.contains(&expired_id), "{current_ids:?}");
    }

    #[test]
    fn supersession_closes_intervals_and_supersedes_links_hook() {
        let store = MemoryStore::in_memory().expect("store");
        let old = timed("version one statement", NOW - 30 * DAY);
        let mut new = timed("version two statement", NOW - DAY);
        new.valid_from = Some(NOW - DAY);
        store.upsert(&old).expect("old");
        store.upsert(&new).expect("new");
        store
            .apply_supersession(&new.id.to_string(), &old.id.to_string())
            .expect("supersede");
        let closed = store
            .get(&old.id.to_string())
            .expect("get")
            .expect("old row kept");
        assert_eq!(
            closed.valid_until,
            Some(NOW - DAY),
            "valid_until = new.valid_from"
        );
        assert!(
            closed.expired_at.is_some(),
            "expired_at = recording instant"
        );
        // Before the boundary the old fact was the visible one...
        let before = ids(&store
            .recall_as_of("version", 10, NOW - 2 * DAY)
            .expect("as_of before"));
        assert!(before.contains(&old.id.to_string()), "{before:?}");
        assert!(!before.contains(&new.id.to_string()), "{before:?}");
        // ...at NOW the new fact holds and the old interval is closed.
        let now_ids = ids(&store.recall_as_of("version", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&new.id.to_string()), "{now_ids:?}");
        assert!(!now_ids.contains(&old.id.to_string()), "{now_ids:?}");

        // Fallback: no valid_from on the new row -> its created_at bounds.
        let old2 = timed("channel note one", NOW - 30 * DAY);
        let new2 = timed("channel note two", NOW - 3 * DAY);
        store.upsert(&old2).expect("old2");
        store.upsert(&new2).expect("new2");
        store
            .add_relation(
                &new2.id.to_string(),
                RelationKind::Supersedes,
                &old2.id.to_string(),
                1.0,
            )
            .expect("supersedes edge");
        let closed2 = store.get(&old2.id.to_string()).expect("get").expect("row");
        assert_eq!(
            closed2.valid_until,
            Some(NOW - 3 * DAY),
            "created_at fallback"
        );
        assert!(closed2.expired_at.is_some());

        // Self-supersession and unknown ids are rejected.
        assert!(
            store
                .apply_supersession(&new.id.to_string(), &new.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession("00000000-0000-0000-0000-000000000099", &old.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession(&new.id.to_string(), "00000000-0000-0000-0000-000000000099")
                .is_err()
        );
    }

    #[test]
    fn entity_boost_lifts_match_only_with_positive_weight_and_floor() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy Alpha server", 0.9, NOW);
        a.tags = vec!["entity:Alpha".into()];
        let mut b = entry(MemoryKind::Fact, "deploy Beta server", 0.9, NOW);
        b.tags = vec!["entity:Beta".into()];
        // Matches the entity tag but neither query term: no text floor,
        // so it must never be lifted into the results by the boost.
        let mut c = entry(MemoryKind::Fact, "unrelated gamma notes", 0.9, NOW);
        c.tags = vec!["entity:Alpha".into()];
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let mut off = RecallQuery::at("deploy Alpha server", NOW);
        off.weights.graph = 0.0;
        off.weights.entity = 0.0;
        off.weights.utility = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_a = base.iter().find(|h| h.entry.id == a.id).expect("a present");
        assert_eq!(base_a.score.entity, 0.0, "zero weight: no entity term");
        assert!(
            !base.iter().any(|h| h.entry.id == c.id),
            "c has no text floor"
        );

        let mut on = RecallQuery::at("deploy Alpha server", NOW);
        on.weights.graph = 0.0;
        on.weights.utility = 0.0;
        on.weights.entity = 0.5;
        let boosted = store.recall_scored(&on, 10).expect("boosted recall");
        let hit_a = boosted
            .iter()
            .find(|h| h.entry.id == a.id)
            .expect("a present");
        let hit_b = boosted
            .iter()
            .find(|h| h.entry.id == b.id)
            .expect("b present");
        // Alpha link weight 1.0 (only entity, first in text), n_linked 1
        // => boost = 1.0 * 0.5 / 1 = 0.5; Beta entry matches no query entity.
        assert!((hit_a.score.entity - 0.5).abs() < 1e-6, "{:?}", hit_a.score);
        assert_eq!(hit_b.score.entity, 0.0);
        assert!(
            hit_a.score.total > base_a.score.total,
            "boost lifts the match"
        );
        assert!(
            !boosted.iter().any(|h| h.entry.id == c.id),
            "entity boost must not surface floor-less entries"
        );
    }

    #[test]
    fn utility_blend_and_record_memory_outcome() {
        let store = MemoryStore::in_memory().expect("store");
        let mut x = entry(MemoryKind::Fact, "utility alpha report", 0.9, NOW);
        x.q_utility = Some(1.0);
        let mut y = entry(MemoryKind::Fact, "utility beta report", 0.9, NOW);
        y.q_utility = Some(0.0);
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");

        // Zero utility weight: learned Q must not move the total.
        let mut off = RecallQuery::at("utility report", NOW);
        off.weights.graph = 0.0;
        off.weights.utility = 0.0;
        off.weights.entity = 0.0;
        let base = store.recall_scored(&off, 10).expect("base");
        let bx = base.iter().find(|h| h.entry.id == x.id).expect("x");
        let by = base.iter().find(|h| h.entry.id == y.id).expect("y");
        assert!(
            (bx.score.total - by.score.total).abs() < 1e-6,
            "symmetric fixtures"
        );

        let mut on = RecallQuery::at("utility report", NOW);
        // Isolate the utility term (other weights 0) so the blend is
        // visible without the [0, 1] total clamp eating it.
        on.weights = crate::rank::RankWeights {
            text: 0.0,
            recency: 0.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.5,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
        };
        let blended = store.recall_scored(&on, 10).expect("blended");
        let hx = blended.iter().find(|h| h.entry.id == x.id).expect("x");
        let hy = blended.iter().find(|h| h.entry.id == y.id).expect("y");
        assert_eq!(hx.score.utility, 1.0);
        assert_eq!(hy.score.utility, 0.0);
        assert!(hx.score.total > hy.score.total + 0.4, "Q blends anteilig");

        // Outcome learning: Q <- Q + 0.1 * (r - Q) from neutral 0.5.
        let mut z = entry(MemoryKind::Fact, "outcome learning entry", 0.5, NOW);
        z.q_utility = None;
        let zid = z.id.to_string();
        store.upsert(&z).expect("z");
        store.record_memory_outcome(&zid, 1.0).expect("reward");
        let after = store.get(&zid).expect("get").expect("row");
        assert!((after.q_utility.expect("q") - 0.55).abs() < 1e-6);
        store.record_memory_outcome(&zid, 0.0).expect("penalty");
        let after2 = store.get(&zid).expect("get").expect("row");
        assert!((after2.q_utility.expect("q") - 0.495).abs() < 1e-6);
        assert!(
            store
                .record_memory_outcome("00000000-0000-0000-0000-000000000099", 1.0)
                .is_err()
        );
    }

    #[test]
    fn v2_fields_persist_through_upsert_and_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "provenance check entry", 0.9, NOW);
        e.valid_from = Some(NOW - DAY);
        e.valid_until = Some(NOW + DAY);
        e.source_text = Some("verbatim snippet from the transcript".into());
        e.state_key = Some("project:provenance".into());
        e.q_utility = Some(0.8);
        store.upsert(&e).expect("upsert");
        let got = store.get(&e.id.to_string()).expect("get").expect("row");
        assert_eq!(got.valid_from, Some(NOW - DAY));
        assert_eq!(got.valid_until, Some(NOW + DAY));
        assert_eq!(got.expired_at, None);
        assert_eq!(
            got.source_text.as_deref(),
            Some("verbatim snippet from the transcript")
        );
        assert_eq!(got.state_key.as_deref(), Some("project:provenance"));
        assert_eq!(got.q_utility, Some(0.8));
        let hits = store.recall("provenance", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].source_text, got.source_text,
            "recall carries source_text"
        );
    }

    #[test]
    fn rrf_fusion_reranks_candidates_when_enabled() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion alpha strong", 0.9, NOW))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion beta", 0.9, NOW))
            .expect("b");
        let mut weighted = RecallQuery::at("fusion alpha strong", NOW);
        weighted.weights.graph = 0.0;
        let base = store.recall_scored(&weighted, 10).expect("weighted");
        assert_eq!(base.len(), 2);
        let mut fused_q = RecallQuery::at("fusion alpha strong", NOW);
        fused_q.weights.graph = 0.0;
        fused_q.weights.fusion = FusionMode::Rrf;
        let fused = store.recall_scored(&fused_q, 10).expect("rrf");
        assert_eq!(fused.len(), 2);
        // Normalised RRF totals: best fused candidate = 1.0 exactly.
        assert!(
            (fused[0].score.total - 1.0).abs() < 1e-6,
            "{:?}",
            fused[0].score
        );
        assert!(fused[0].score.total > fused[1].score.total);
        // The strong text+total winner stays first under fusion too.
        assert_eq!(fused[0].entry.text, "fusion alpha strong");
    }

    /// Pin (as-of path): an entry valid at `as_of` but outside the
    /// newest 500 rows must still be found — the as-of predicate runs
    /// before the candidate cap.
    #[test]
    fn as_of_recall_finds_entry_beyond_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let target = timed("ancient valid fact", NOW - 1000 * DAY);
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let f = timed(
                &format!("fresh filler {i}"),
                NOW - 10 * DAY + i64::from(i) * 60,
            );
            store.upsert(&f).expect("filler");
        }
        // At NOW-500d the fillers did not exist yet (created later);
        // the target was valid. Taking the 500 newest rows first and
        // filtering them all away would return 0 hits.
        let hits = store
            .recall_as_of("", 10, NOW - 500 * DAY)
            .expect("as_of recall");
        assert_eq!(hits.len(), 1, "only the then-valid target: {hits:?}");
        assert_eq!(hits[0].id.to_string(), target_id);
        let text_hits = store
            .recall_as_of("ancient", 10, NOW - 500 * DAY)
            .expect("as_of text recall");
        assert!(
            text_hits.iter().any(|h| h.id.to_string() == target_id),
            "text as-of finds the target too"
        );
    }

    /// Pin: a legacy state file whose rows carry `entity:` tags but no
    /// entity links gets its links backfilled on open, and the boost
    /// fires through recall immediately.
    #[test]
    fn entity_links_backfilled_on_open_for_legacy_state() {
        let dir = std::env::temp_dir().join(format!("pc-entity-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut e = entry(MemoryKind::Fact, "deploy Alpha server", 0.9, NOW);
        e.created_at = 1000;
        e.last_used_at = 2000;
        e.tags = vec!["entity:Alpha".into()];
        let id = e.id.to_string();
        let mut state = MemoryDbState {
            next_seq: 1,
            ..Default::default()
        };
        state.entries.insert(
            id.clone(),
            StoredMemoryEntry {
                entry: e,
                normalized_text: String::new(),
                confidence_anchor: Some(0.9),
                seq: 0,
            },
        );
        // `entity_links` intentionally left empty (legacy file).
        write_state_file(&path, &state);

        let store = MemoryStore::open(&path).expect("open migrates");
        {
            let guard = store.read_inner().expect("read");
            let link = guard
                .state
                .entity_links
                .iter()
                .find(|l| l.entity_tag == "entity:alpha" && l.entry_id == id)
                .expect("entity link backfilled for legacy row");
            assert!(
                (link.weight() - 1.0).abs() < 1e-9,
                "primary entity weight: {}",
                link.weight()
            );
        }
        // And the boost actually fires through recall now.
        let q = RecallQuery::at("deploy Alpha server", 3000);
        let hits = store.recall_scored(&q, 5).expect("recall");
        let hit = hits
            .iter()
            .find(|h| h.entry.id.to_string() == id)
            .expect("legacy row recalled");
        assert!(hit.score.entity > 0.0, "entity boost live: {:?}", hit.score);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reopen + same-id replace: the new text matches, the old text is
    /// gone (no ghost index rows can exist — text search derives from
    /// the stored text itself).
    #[test]
    fn reopen_then_same_id_replace_leaves_no_ghost_terms() {
        let dir = std::env::temp_dir().join(format!("pc-reopen-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let id = {
            let store = MemoryStore::open(&path).expect("open");
            let e = entry(MemoryKind::Fact, "alpha original wording", 0.9, NOW);
            store.upsert(&e).expect("upsert");
            e.id.to_string()
        };
        let store = MemoryStore::open(&path).expect("reopen");
        let mut e = store.get(&id).expect("get").expect("row");
        e.text = "beta replaced wording".to_owned();
        store.upsert(&e).expect("same-id replace after reopen");
        assert_eq!(store.recall("beta", 5).expect("beta").len(), 1);
        assert!(store.recall("alpha", 5).expect("alpha gone").is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt `PCMEM01` payload surfaces from `open` as a parse
    /// error naming the reason, and the failed open leaves the file
    /// untouched (retryable, never silently rewritten).
    #[test]
    fn corrupt_file_errors_on_open_and_is_left_untouched() {
        let dir = std::env::temp_dir().join(format!("pc-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let mut bytes = FILE_HEADER.to_vec();
        bytes.extend_from_slice(b"{not json");
        std::fs::write(&path, &bytes).expect("write corrupt file");
        match MemoryStore::open(&path) {
            Ok(_) => panic!("corrupt file must error, not silently start clean"),
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("parse"), "error must name the reason: {msg}");
            }
        }
        assert_eq!(
            std::fs::read(&path).expect("read back"),
            bytes,
            "failed open leaves the file untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
