//! `MemoryStore` handle, open paths, shared helpers and defs.

use primecortex_db::db::Tx;
use primecortex_db::{Db, Durability, FtsDef, IndexDef, Key, Options, TableDef};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::migrate;
use super::state::{StoredEntityLink, StoredMemoryEntry, StoredRelation, kind_str};

/// Entries table.
pub(crate) const T_ENTRIES: &str = "entries";
/// Relations table.
pub(crate) const T_RELATIONS: &str = "relations";
/// Entity-links table.
pub(crate) const T_ENTITY_LINKS: &str = "entity_links";
/// Lessons table.
pub(crate) const T_LESSONS: &str = "lessons";
/// Counters table.
pub(crate) const T_COUNTERS: &str = "counters";
/// Counter row key.
pub(crate) const COUNTERS_KEY: &[u8] = b"next";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Map a CortexDB error onto the store error type.
pub(crate) fn db_err(e: primecortex_db::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(format!("memory store (cortexdb): {e}"))
}

/// Run a write closure that reports store errors (see the session
/// store for the rationale): the closure error aborts the
/// transaction via a sentinel and is handed back unchanged.
pub(crate) fn write_tx<T>(db: &Db, f: impl FnOnce(&mut Tx<'_>) -> Result<T>) -> Result<T> {
    let aborted: std::cell::RefCell<Option<PrimeCortexError>> = std::cell::RefCell::new(None);
    let result = db.write(|tx| match f(tx) {
        Ok(value) => Ok(value),
        Err(e) => {
            *aborted.borrow_mut() = Some(e);
            Err(primecortex_db::Error::Codec(
                "store transaction aborted".to_owned(),
            ))
        }
    });
    match result {
        Ok(value) => Ok(value),
        Err(e) => match aborted.into_inner() {
            Some(user_err) => Err(user_err),
            None => Err(db_err(e)),
        },
    }
}

/// Entry key (id string field).
pub(crate) fn entry_key(id: &str) -> Vec<u8> {
    Key::new().str(id).into_bytes()
}

/// Relation key `(entry_id, relation, target_id)`.
pub(crate) fn relation_key(entry_id: &str, relation: &str, target_id: &str) -> Vec<u8> {
    Key::new()
        .str(entry_id)
        .str(relation)
        .str(target_id)
        .into_bytes()
}

/// FTS text of one stored entry.
fn extract_entry_text(value: &[u8]) -> String {
    serde_json::from_slice::<StoredMemoryEntry>(value)
        .map_or_else(|_| String::new(), |stored| stored.entry.text)
}

/// Dedup index key of one stored entry (empty normalized text is
/// never indexed: it never dedups).
fn extract_dedup_key(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<StoredMemoryEntry>(value).map_or_else(
        |_| Vec::new(),
        |stored| {
            if stored.normalized_text.is_empty() {
                Vec::new()
            } else {
                vec![
                    format!(
                        "{}\u{1f}{}",
                        kind_str(stored.entry.kind),
                        stored.normalized_text
                    )
                    .into_bytes(),
                ]
            }
        },
    )
}

/// Tag index keys of one stored entry (lowercased tag names).
fn extract_tag_keys(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<StoredMemoryEntry>(value).map_or_else(
        |_| Vec::new(),
        |stored| {
            stored
                .entry
                .tags
                .iter()
                .map(|t| t.to_lowercase().into_bytes())
                .collect()
        },
    )
}

/// Target index key of one stored relation.
fn extract_relation_target(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<StoredRelation>(value)
        .map_or_else(|_| Vec::new(), |rel| vec![rel.target_id.into_bytes()])
}

/// Relation-kind index key of one stored relation.
fn extract_relation_kind(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<StoredRelation>(value)
        .map_or_else(|_| Vec::new(), |rel| vec![rel.relation.into_bytes()])
}

/// Entry index key of one stored entity link.
fn extract_link_entry(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<StoredEntityLink>(value)
        .map_or_else(|_| Vec::new(), |link| vec![link.entry_id.into_bytes()])
}

/// Register every memory table (idempotent).
pub(crate) fn define_tables(db: &Db) -> Result<()> {
    db.define(
        TableDef::new(T_ENTRIES)
            .with_fts(FtsDef::new(extract_entry_text))
            .with_index(IndexDef::new("dedup", extract_dedup_key))
            .with_index(IndexDef::new("tag", extract_tag_keys)),
    )
    .map_err(db_err)?;
    db.define(
        TableDef::new(T_RELATIONS)
            .with_index(IndexDef::new("target", extract_relation_target))
            .with_index(IndexDef::new("relation", extract_relation_kind)),
    )
    .map_err(db_err)?;
    db.define(TableDef::new(T_ENTITY_LINKS).with_index(IndexDef::new("entry", extract_link_entry)))
        .map_err(db_err)?;
    db.define(
        TableDef::new(T_LESSONS)
            .with_index(IndexDef::new(
                crate::lessons_index::IDX_SCOPE_EXACT,
                crate::lessons_index::extract_scope_exact,
            ))
            .with_index(IndexDef::new(
                crate::lessons_index::IDX_SCOPE_BUCKET,
                crate::lessons_index::extract_scope_bucket,
            ))
            .with_index(IndexDef::new(
                crate::lessons_index::IDX_ERROR_EXACT,
                crate::lessons_index::extract_error_exact,
            ))
            .with_index(IndexDef::new(
                crate::lessons_index::IDX_ERROR_TOKEN,
                crate::lessons_index::extract_error_token,
            )),
    )
    .map_err(db_err)?;
    // Its own keyspace beside `lessons` (T44 rejected ledger).
    db.define(TableDef::new(crate::lesson_ledger::T_LESSON_REJECTED))
        .map_err(db_err)?;
    // Append-only evidence slices (session store is separate; these
    // rows ride the memory store so a lesson's evidence survives
    // with it — see `crate::lesson_evidence`).
    db.define(TableDef::new(crate::lesson_evidence::T_LESSON_EVIDENCE))
        .map_err(db_err)?;
    db.define(TableDef::new(T_COUNTERS)).map_err(db_err)?;
    db.define(TableDef::new(crate::lesson_utility::T_LESSON_UTILITY))
        .map_err(db_err)?;
    db.define(TableDef::new(crate::lesson_utility::T_SESSION_VERDICTS))
        .map_err(db_err)?;
    db.define(TableDef::new(crate::episodes::T_EPISODES))
        .map_err(db_err)?;
    db.define(TableDef::new(crate::scope_seq::T_SCOPE_SEQ))
        .map_err(db_err)?;
    db.define(TableDef::new(crate::scope_seq::T_CONTRADICTIONS))
        .map_err(db_err)?;
    Ok(())
}

/// Next-entry-seq counter row (`counters` table).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SeqCounter {
    /// Next insertion sequence handed to a fresh entry row.
    #[serde(default)]
    pub(crate) next_seq: u64,
}

/// Read the seq counter inside a write transaction.
pub(crate) fn seq_counter_tx(tx: &Tx<'_>) -> Result<SeqCounter> {
    let stored: Option<SeqCounter> = tx.get_json(T_COUNTERS, COUNTERS_KEY).map_err(db_err)?;
    Ok(stored.unwrap_or_default())
}

/// Write the seq counter inside a write transaction.
pub(crate) fn put_seq_counter_tx(tx: &mut Tx<'_>, counter: &SeqCounter) -> Result<()> {
    tx.put_json(T_COUNTERS, COUNTERS_KEY, counter)
        .map_err(db_err)
}

/// Lesson-evidence rows retained per (lesson, session) — the cap
/// the evidence writer enforces (T44): older turns of the same
/// session are dropped on write.
pub(crate) const MAX_EVIDENCE_PER_LESSON_SESSION: usize = 8;

/// Fetch one stored entry by id from a read view of the db.
pub(crate) fn fetch_stored(db: &Db, id: &str) -> Result<Option<StoredMemoryEntry>> {
    match db.get(T_ENTRIES, &entry_key(id)).map_err(db_err)? {
        Some(bytes) => Ok(Some(super::upsert::decode_entry(&bytes)?)),
        None => Ok(None),
    }
}

fn temp_dir() -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "primecortex-memory-mem-{}-{seq}",
        std::process::id()
    ))
}

/// Local-first memory store on CortexDB. `Send + Sync`.
pub struct MemoryStore {
    pub(crate) db: Db,
    /// Legacy file path for file-backed stores (`None` = ephemeral).
    pub(crate) legacy_path: Option<PathBuf>,
    /// Temp db dir of an ephemeral store, removed on drop.
    pub(crate) tmp_dir: Option<PathBuf>,
}

impl Drop for MemoryStore {
    fn drop(&mut self) {
        if let Some(dir) = &self.tmp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl MemoryStore {
    /// Open (creating if needed) the store at `path`, or `:memory:`.
    /// Legacy `PCMEM01` files migrate resumably; corrupt input
    /// fails closed naming the backup path. Lessons past their TTL
    /// are pruned in one transaction after migration.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        // Durability::Normal for memory (see session store docs).
        let options = Options::default().durability(Durability::Normal);
        Self::open_with_options(path, options)
    }

    /// Open with explicit CortexDB options (test fault injection).
    pub(crate) fn open_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Self::in_memory();
        }
        if path.exists() && path.is_dir() {
            return Err(PrimeCortexError::Storage(format!(
                "memory store path {} is a directory",
                path.display()
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Storage(format!("create {}: {e}", parent.display()))
            })?;
        }
        let db = migrate::open_db(path, options)?;
        let store = Self {
            db,
            legacy_path: Some(path.to_path_buf()),
            tmp_dir: None,
        };
        // LEARN-13/E5 retention on file-backed open: lesson
        // prune + caps + the decay_stale caller (see
        // `store::retention` for cadence and caps).
        store.run_open_retention()?;
        Ok(store)
    }

    /// Ephemeral in-memory store (tests, evals): unique temp db dir
    /// with `Durability::Normal`, removed on drop.
    pub fn in_memory() -> Result<Self> {
        let dir = temp_dir();
        let db = Db::open(&dir, Options::default()).map_err(db_err)?;
        define_tables(&db)?;
        migrate::chmod_db_dir(&dir);
        Ok(Self {
            db,
            legacy_path: None,
            tmp_dir: Some(dir),
        })
    }

    /// The underlying CortexDB handle (crate-internal sharing).
    pub(crate) fn db_handle(&self) -> &Db {
        &self.db
    }

    /// Legacy file path for file-backed stores (`None` = ephemeral).
    pub fn legacy_path(&self) -> Option<&Path> {
        self.legacy_path.as_deref()
    }
}
