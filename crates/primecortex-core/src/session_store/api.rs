//! `SessionStore` handle, open paths, shared helpers and table defs.

use primecortex_db::db::Tx;
use primecortex_db::{Db, Durability, FtsDef, IndexDef, Key, Options, TableDef};
use primecortex_types::{Message, PrimeCortexError, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::media_policy::MediaPolicy;
use super::migrate;
use super::search::message_search_text;
use super::state::{Counters, LedgerEntry, StoredSessionMeta};

/// CortexDB table names (schema lives in code, registered at open).
pub(crate) const T_META: &str = "session_meta";
/// Messages table.
pub(crate) const T_MESSAGES: &str = "messages";
/// Wire-id index table.
pub(crate) const T_WIRE: &str = "wire_sessions";
/// Reflections table.
pub(crate) const T_REFLECTIONS: &str = "reflections";
/// Turn-injections table.
pub(crate) const T_INJECTIONS: &str = "turn_injections";
/// Ledger table.
pub(crate) const T_LEDGER: &str = "ledger";
/// Counters table.
pub(crate) const T_COUNTERS: &str = "counters";
/// Counter row key.
pub(crate) const COUNTERS_KEY: &[u8] = b"next";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Map a CortexDB error onto the store error type.
pub(crate) fn db_err(e: primecortex_db::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(format!("session store (cortexdb): {e}"))
}

/// Run a write closure that reports store errors: the closure's
/// error aborts the transaction (via a sentinel CortexDB error that
/// is never returned to callers) and is handed back unchanged;
/// CortexDB failures (commit/IO) map through [`db_err`].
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

/// Key for one `session_meta` row.
pub(crate) fn meta_key(session_id: &str) -> Vec<u8> {
    Key::new().str(session_id).into_bytes()
}

/// Key prefix of all rows of one session in a `(session_id, seq)` table.
pub(crate) fn session_prefix(session_id: &str) -> Vec<u8> {
    Key::new().str(session_id).into_bytes()
}

/// Key of message `seq` of one session.
pub(crate) fn message_key(session_id: &str, seq: u64) -> Vec<u8> {
    Key::new().str(session_id).u64(seq).into_bytes()
}

/// FTS text of one stored `Message` JSON value.
fn extract_message_text(value: &[u8]) -> String {
    serde_json::from_slice::<Message>(value)
        .map_or_else(|_| String::new(), |message| message_search_text(&message))
}

/// `session_id` index key of one stored ledger row.
fn extract_ledger_session(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<LedgerEntry>(value)
        .map_or_else(|_| Vec::new(), |entry| vec![entry.session_id.into_bytes()])
}

/// `effect_key` index key of one stored ledger row.
fn extract_ledger_effect(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<LedgerEntry>(value)
        .map_or_else(|_| Vec::new(), |entry| vec![entry.effect_key.into_bytes()])
}

/// `session_id` index key of one stored reflection row.
fn extract_reflection_session(value: &[u8]) -> Vec<Vec<u8>> {
    serde_json::from_slice::<super::state::StoredReflection>(value)
        .map_or_else(|_| Vec::new(), |row| vec![row.session_id.into_bytes()])
}

/// Register every session table (idempotent; indexes/FTS rebuild
/// from current values on each open).
pub(crate) fn define_tables(db: &Db) -> Result<()> {
    db.define(TableDef::new(T_META)).map_err(db_err)?;
    db.define(TableDef::new(T_MESSAGES).with_fts(FtsDef::new(extract_message_text)))
        .map_err(db_err)?;
    db.define(TableDef::new(T_WIRE)).map_err(db_err)?;
    db.define(
        TableDef::new(T_REFLECTIONS)
            .with_index(IndexDef::new("session", extract_reflection_session)),
    )
    .map_err(db_err)?;
    db.define(TableDef::new(T_INJECTIONS)).map_err(db_err)?;
    db.define(
        TableDef::new(T_LEDGER)
            .with_index(IndexDef::new("session_id", extract_ledger_session))
            .with_index(IndexDef::new("effect_key", extract_ledger_effect)),
    )
    .map_err(db_err)?;
    db.define(TableDef::new(T_COUNTERS)).map_err(db_err)?;
    Ok(())
}

/// Read the counters row inside a write transaction (defaults when
/// the row was never written, e.g. a fresh database).
pub(crate) fn counters_tx(tx: &Tx<'_>) -> Result<Counters> {
    let stored: Option<Counters> = tx.get_json(T_COUNTERS, COUNTERS_KEY).map_err(db_err)?;
    Ok(stored.unwrap_or_default())
}

/// Write the counters row inside a write transaction.
pub(crate) fn put_counters_tx(tx: &mut Tx<'_>, counters: &Counters) -> Result<()> {
    tx.put_json(T_COUNTERS, COUNTERS_KEY, counters)
        .map_err(db_err)
}

/// Read one session meta row by id string (`Ok(None)` = unknown).
pub(crate) fn read_meta(db: &Db, session_id: &str) -> Result<Option<StoredSessionMeta>> {
    match db.get(T_META, &meta_key(session_id)).map_err(db_err)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
            PrimeCortexError::Storage(format!("session meta decode: {e}"))
        })?)),
        None => Ok(None),
    }
}

/// Read the transcript of one session in seq order (empty when the
/// session has no messages; caller checks meta existence first).
pub(crate) fn read_messages(db: &Db, session_id: &str) -> Result<Vec<Message>> {
    let prefix = session_prefix(session_id);
    let rows = db.scan_prefix(T_MESSAGES, &prefix).map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for (_, bytes) in rows {
        out.push(
            serde_json::from_slice::<Message>(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("stored message decode: {e}")))?,
        );
    }
    Ok(out)
}

/// Temp directory for an `in_memory()` store (removed on drop).
fn temp_dir() -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "primecortex-session-mem-{}-{seq}",
        std::process::id()
    ))
}

/// Pure-Rust session persistence on CortexDB (see module docs).
pub struct SessionStore {
    pub(crate) db: Db,
    /// Legacy file path for file-backed stores (`None` = ephemeral).
    pub(crate) legacy_path: Option<PathBuf>,
    /// Temp db dir of an ephemeral store, removed best-effort on drop.
    pub(crate) tmp_dir: Option<PathBuf>,
    /// Media persistence policy for future saves (default `Keep`;
    /// see [`super::media_policy`]).
    pub(crate) media_policy: MediaPolicy,
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        if let Some(dir) = &self.tmp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl SessionStore {
    /// Open (creating if needed) the store at `path`, or `:memory:`.
    ///
    /// The database lives at `<path>.cdb/`; a legacy `PCSES01` file
    /// at `path` migrates resumably (see `migrate`), a SQLite-header
    /// file fails closed naming its `.pre-cortexdb.bak` backup
    /// (E4: no importer, never a silent fresh start), and corrupt
    /// legacy input fails closed naming the backup path.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        // Durability::Full for sessions: transcripts are the audit
        // trail (see module docs).
        let options = Options::default().durability(Durability::Full);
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
                "session store path {} is a directory",
                path.display()
            )));
        }
        let db = migrate::open_db(path, options)?;
        Ok(Self {
            db,
            legacy_path: Some(path.to_path_buf()),
            tmp_dir: None,
            media_policy: MediaPolicy::Keep,
        })
    }

    /// Ephemeral in-memory store (tests, evals): a unique temp db
    /// dir with `Durability::Normal`, removed on drop.
    pub fn in_memory() -> Result<Self> {
        let dir = temp_dir();
        let options = Options::default().durability(Durability::Normal);
        let db = Db::open(&dir, options).map_err(db_err)?;
        define_tables(&db)?;
        migrate::chmod_db_dir(&dir);
        Ok(Self {
            db,
            legacy_path: None,
            tmp_dir: Some(dir),
            media_policy: MediaPolicy::Keep,
        })
    }

    /// Legacy file path for file-backed stores (`None` = ephemeral).
    pub fn legacy_path(&self) -> Option<&Path> {
        self.legacy_path.as_deref()
    }

    /// The underlying CortexDB handle (crate-internal sharing).
    pub(crate) fn db_handle(&self) -> &Db {
        &self.db
    }

    /// `(Session, transcript)` pair by id (loud `NotFound`).
    pub(crate) fn load_by_str(
        &self,
        session_id: &str,
    ) -> Result<(primecortex_types::Session, Vec<Message>)> {
        let Some(meta) = read_meta(&self.db, session_id)? else {
            return Err(PrimeCortexError::NotFound(format!("session {session_id}")));
        };
        let messages = read_messages(&self.db, session_id)?;
        Ok((meta.session, messages))
    }
}
