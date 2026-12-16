//! Open + resumable migration from a legacy `PCSES01` document.
//!
//! Algorithm (per spec): copy the legacy file to a fresh
//! `<path>.pre-cortexdb.bak` (never overwriting an existing backup,
//! `sync_all` after the copy); parse; write a `__migration` marker
//! (`phase: "copying"`) into the new db; copy rows in batches of
//! 5_000 per transaction (puts are key-idempotent, so a rerun
//! resumes by re-putting); verify per-table counts, spot equality
//! and the ledger chain; only then write `phase: "done"` and rename
//! the legacy file onto the backup path. Any failure before the
//! rename leaves the legacy file untouched and the marker at
//! `"copying"`, and fails closed with a `Storage` error naming the
//! backup path. A `SQLite format 3` header fails closed the
//! same way (E4: no SQLite importer; never a silent fresh start
//! over existing data — move the file aside for an empty store).

use primecortex_db::{Db, Key, Options};
use primecortex_types::PrimeCortexError;
use primecortex_types::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::api::{COUNTERS_KEY, T_COUNTERS, db_err, define_tables, message_key, meta_key};
use super::legacy::SessionDbState;
use super::state::{Counters, StoredSessionMeta};

/// Legacy magic header.
pub(crate) const STORE_MAGIC: &str = "PCSES01\n";
/// Migration marker table.
pub(crate) const MARKER_TABLE: &str = "__migration";
/// Migration marker row key.
pub(crate) const MARKER_KEY: &[u8] = b"migration";
/// Rows per migration transaction.
const BATCH: usize = 5_000;

/// Migration progress marker stored in the `__migration` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MigrationMarker {
    /// Legacy source header (`PCSES01`, `sqlite`, or `none`).
    pub(crate) source_header: String,
    /// `"copying"` while a migration is incomplete, else `"done"`.
    pub(crate) phase: String,
    /// Expected per-table row counts recorded before the copy.
    pub(crate) counts: BTreeMap<String, usize>,
}

/// `chmod 0700` the db dir where supported (best-effort).
pub(crate) fn chmod_db_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// First free `<path>.pre-cortexdb.bak` (`.1`, `.2`, …) path.
pub(crate) fn free_backup_path(path: &Path) -> PathBuf {
    let first = PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
    if !first.exists() {
        return first;
    }
    for n in 1.. {
        let candidate = PathBuf::from(format!("{}.pre-cortexdb.bak.{n}", path.display()));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Copy `src` to `dst` and `sync_all` the backup file. On Unix the
/// new file is created with mode `0600` before any byte is written
/// (the backup holds full transcripts; no window at the legacy
/// file's mode).
fn copy_and_sync(src: &Path, dst: &Path) -> Result<()> {
    use std::io::Write as _;
    let bytes = std::fs::read(src).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "back up {} to {}: {e}",
            src.display(),
            dst.display()
        ))
    })?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(dst)
        .map_err(|e| PrimeCortexError::Storage(format!("create backup {}: {e}", dst.display())))?;
    file.write_all(&bytes)
        .map_err(|e| PrimeCortexError::Storage(format!("write backup {}: {e}", dst.display())))?;
    file.sync_all()
        .map_err(|e| PrimeCortexError::Storage(format!("sync backup {}: {e}", dst.display())))?;
    Ok(())
}

/// Read the migration marker, if present.
fn read_marker(db: &Db) -> Result<Option<MigrationMarker>> {
    match db.get(MARKER_TABLE, MARKER_KEY).map_err(db_err)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
            PrimeCortexError::Storage(format!("migration marker decode: {e}"))
        })?)),
        None => Ok(None),
    }
}

/// Write the migration marker in one transaction.
fn write_marker(db: &Db, marker: &MigrationMarker) -> Result<()> {
    db.write(|tx| tx.put_json(MARKER_TABLE, MARKER_KEY, marker))
        .map_err(db_err)
}

/// Suffix for backup paths in error messages.
fn backup_note(backup: &Path) -> String {
    format!("backup preserved at {}", backup.display())
}

/// Open the db for `legacy_path`, migrating when required.
pub(crate) fn open_db(legacy_path: &Path, options: Options) -> Result<Db> {
    let cdb_dir = PathBuf::from(format!("{}.cdb", legacy_path.display()));
    let cdb_existed = cdb_dir.exists();
    let db = Db::open(&cdb_dir, options).map_err(db_err)?;
    define_tables(&db)?;
    chmod_db_dir(&cdb_dir);
    let marker = read_marker(&db)?;
    let legacy_exists = legacy_path.is_file();
    let copying = marker.as_ref().is_some_and(|m| m.phase == "copying");
    if legacy_exists && (copying || marker.is_none()) {
        migrate_legacy(&db, legacy_path)?;
        return Ok(db);
    }
    if legacy_exists {
        tracing::warn!(
            "leftover legacy session file {} left untouched (cortexdb at {} is authoritative)",
            legacy_path.display(),
            cdb_dir.display()
        );
    }
    if !cdb_existed && marker.is_none() {
        write_marker(
            &db,
            &MigrationMarker {
                source_header: "none".to_owned(),
                phase: "done".to_owned(),
                counts: BTreeMap::new(),
            },
        )?;
    }
    Ok(db)
}

/// One legacy row ready to copy: `(table, key, JSON value bytes)`.
type CopyRow = (&'static str, Vec<u8>, Vec<u8>);

fn json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(PrimeCortexError::from)
}

/// Flatten the parsed legacy state into copy rows (counters last,
/// written by the caller once the rows they number are in).
fn legacy_rows(state: &SessionDbState) -> Result<Vec<CopyRow>> {
    use super::api::{T_INJECTIONS, T_LEDGER, T_MESSAGES, T_META, T_REFLECTIONS, T_WIRE};
    let mut rows: Vec<CopyRow> = Vec::new();
    for (sid, stored) in &state.sessions {
        let meta = StoredSessionMeta {
            session: stored.session.clone(),
            parent_id: stored.parent_id,
            holdout_arm: stored.holdout_arm.clone(),
        };
        rows.push((T_META, meta_key(sid), json_bytes(&meta)?));
        for (seq, message) in stored.messages.iter().enumerate() {
            let seq = u64::try_from(seq).unwrap_or(u64::MAX);
            rows.push((T_MESSAGES, message_key(sid, seq), json_bytes(message)?));
        }
    }
    for (wire_id, sid) in &state.wire_sessions {
        rows.push((T_WIRE, wire_id.as_bytes().to_vec(), sid.as_bytes().to_vec()));
    }
    for reflection in &state.reflections {
        let id = u64::try_from(reflection.id.max(0)).unwrap_or(0);
        rows.push((
            T_REFLECTIONS,
            Key::new().u64(id).into_bytes(),
            json_bytes(reflection)?,
        ));
    }
    for injection in &state.turn_injections {
        let seq = u64::try_from(injection.seq.max(0)).unwrap_or(0);
        rows.push((
            T_INJECTIONS,
            Key::new().str(&injection.session_id).u64(seq).into_bytes(),
            json_bytes(injection)?,
        ));
    }
    for entry in &state.ledger {
        let seq = u64::try_from(entry.seq.max(0)).unwrap_or(0);
        rows.push((
            T_LEDGER,
            Key::new().u64(seq).into_bytes(),
            json_bytes(entry)?,
        ));
    }
    Ok(rows)
}

/// Expected per-table counts of a parsed legacy state.
fn expected_counts(state: &SessionDbState) -> BTreeMap<String, usize> {
    use super::api::{T_INJECTIONS, T_LEDGER, T_MESSAGES, T_META, T_REFLECTIONS, T_WIRE};
    let mut counts = BTreeMap::new();
    counts.insert(T_META.to_owned(), state.sessions.len());
    counts.insert(
        T_MESSAGES.to_owned(),
        state.sessions.values().map(|s| s.messages.len()).sum(),
    );
    counts.insert(T_WIRE.to_owned(), state.wire_sessions.len());
    counts.insert(T_REFLECTIONS.to_owned(), state.reflections.len());
    counts.insert(T_INJECTIONS.to_owned(), state.turn_injections.len());
    counts.insert(T_LEDGER.to_owned(), state.ledger.len());
    counts
}

/// Run the migration copy for one legacy file at `legacy_path`.
fn migrate_legacy(db: &Db, legacy_path: &Path) -> Result<()> {
    let backup = free_backup_path(legacy_path);
    copy_and_sync(legacy_path, &backup)?;
    let bytes = std::fs::read(legacy_path).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "read legacy session file {} ({}): {e}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        // A 0-byte/whitespace-only file holds no data: back it up
        // like any legacy file and start the fresh db (only
        // non-empty unparseable content fails closed).
        tracing::warn!(
            "legacy session file {} is empty; backed up to {} and a fresh cortexdb store started",
            legacy_path.display(),
            backup.display()
        );
        write_marker(
            db,
            &MigrationMarker {
                source_header: "empty".to_owned(),
                phase: "done".to_owned(),
                counts: BTreeMap::new(),
            },
        )?;
        finish_rename(legacy_path, &backup);
        return Ok(());
    }
    if bytes.starts_with(b"SQLite format 3\0") {
        // E4: no SQLite importer exists. Fail closed like
        // corrupt legacy input instead of silently discarding
        // the data behind a fresh empty store: the backup copy
        // above preserves the bytes, the original stays in
        // place, and the operator (or a future importer) decides.
        return Err(PrimeCortexError::Storage(format!(
            "legacy SQLite session file {} is not imported (no SQLite importer); {}; \
             refusing to start fresh over existing data — move the file aside to start an empty store",
            legacy_path.display(),
            backup_note(&backup)
        )));
    }
    let Some(rest) = bytes.strip_prefix(STORE_MAGIC.as_bytes()) else {
        return Err(PrimeCortexError::Storage(format!(
            "unrecognized legacy session file {} ({}); refusing to start fresh over existing data",
            legacy_path.display(),
            backup_note(&backup)
        )));
    };
    let mut state: SessionDbState = serde_json::from_slice(rest).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "parse legacy session state in {} ({}): {e}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    if state.schema_version > crate::session_store::SCHEMA_VERSION {
        return Err(PrimeCortexError::Storage(format!(
            "session schema version {} is newer than supported {}; upgrade primecortex to open this database ({})",
            state.schema_version,
            crate::session_store::SCHEMA_VERSION,
            backup_note(&backup)
        )));
    }
    state.repair_counters();
    state.schema_version = crate::session_store::SCHEMA_VERSION;
    // Wire-id backfill from legacy ACP title markers (same rule the
    // old open applied to loaded documents).
    let mut backfill: Vec<(String, String)> = Vec::new();
    for (sid, stored) in &state.sessions {
        if let Some(title) = &stored.session.title
            && let Some(rest) = title.strip_prefix("acp:")
            && let Some((wire_id, _)) = rest.split_once('\u{1f}')
            && !wire_id.is_empty()
            && !state.wire_sessions.contains_key(wire_id)
        {
            backfill.push((wire_id.to_owned(), sid.clone()));
        }
    }
    for (wire_id, sid) in backfill {
        state.wire_sessions.insert(wire_id, sid);
    }
    let counts = expected_counts(&state);
    write_marker(
        db,
        &MigrationMarker {
            source_header: "PCSES01".to_owned(),
            phase: "copying".to_owned(),
            counts: counts.clone(),
        },
    )?;
    let counters = Counters {
        next_reflection_id: state.next_reflection_id,
        next_injection_seq: state.next_injection_seq,
        next_ledger_seq: state.next_ledger_seq,
        turn_index_by_session: std::collections::HashMap::new(),
    };
    for batch in legacy_rows(&state)?.chunks(BATCH) {
        let batch: Vec<CopyRow> = batch.to_vec();
        db.write(|tx| {
            for (table, key, value) in &batch {
                tx.put(table, key, value)?;
            }
            Ok(())
        })
        .map_err(db_err)?;
    }
    db.write(|tx| tx.put_json(T_COUNTERS, COUNTERS_KEY, &counters))
        .map_err(db_err)?;
    super::migrate_verify::verify_migration(db, &state, &counts).map_err(|reason| {
        PrimeCortexError::Storage(format!(
            "session migration verification failed ({reason}); legacy file {} left in place, {}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    write_marker(
        db,
        &MigrationMarker {
            source_header: "PCSES01".to_owned(),
            phase: "done".to_owned(),
            counts,
        },
    )?;
    finish_rename(legacy_path, &backup);
    Ok(())
}

/// Rename the legacy file onto its backup path (best-effort: the
/// migration is verified and marked done either way; a leftover is
/// logged on the next open).
fn finish_rename(legacy_path: &Path, backup: &Path) {
    // The renamed legacy file becomes the backup: tighten its mode
    // to 0600 first so the backup never sits at the legacy mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(legacy_path, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = std::fs::rename(legacy_path, backup) {
        tracing::warn!(
            "session migration done but renaming {} onto {} failed: {e}",
            legacy_path.display(),
            backup.display()
        );
    }
}
