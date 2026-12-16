//! Open + resumable migration from a legacy `PCMEM01` document.
//! Same algorithm as the session store: backup copy + sync, parse,
//! `__migration` marker `copying`, 5_000-row idempotent batches,
//! verify counts/spot equality/counters, marker `done`, rename the
//! legacy file onto the backup. SQLite-header files fail closed
//! naming the backup (E4: no importer; never a silent fresh start
//! over existing data).

use primecortex_db::{Db, Key, Options};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::api::{COUNTERS_KEY, SeqCounter, T_COUNTERS, db_err, define_tables, entry_key};
use super::heal::cleanup_state;
use super::state::MemoryDbState;

/// Legacy header.
pub(crate) const FILE_HEADER: &[u8] = b"PCMEM01\n";
/// Migration marker table.
pub(crate) const MARKER_TABLE: &str = "__migration";
/// Migration marker row key.
pub(crate) const MARKER_KEY: &[u8] = b"migration";
/// Rows per migration transaction.
const BATCH: usize = 5_000;

/// Migration progress marker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MigrationMarker {
    /// Legacy source header (`PCMEM01`, `sqlite`, or `none`).
    pub(crate) source_header: String,
    /// `"copying"` while incomplete, else `"done"`.
    pub(crate) phase: String,
    /// Expected per-table row counts.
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
/// (the backup holds the full memory corpus; no window at the
/// legacy file's mode).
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
            "leftover legacy memory file {} left untouched (cortexdb at {} is authoritative)",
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

/// One legacy row ready to copy: `(table, key, value bytes)`.
type CopyRow = (&'static str, Vec<u8>, Vec<u8>);

fn json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(PrimeCortexError::from)
}

/// Flatten the healed legacy state into copy rows.
fn legacy_rows(state: &MemoryDbState) -> Result<Vec<CopyRow>> {
    use super::api::{T_ENTITY_LINKS, T_ENTRIES, T_LESSONS, T_RELATIONS};
    let mut rows: Vec<CopyRow> = Vec::new();
    for (id, stored) in &state.entries {
        rows.push((T_ENTRIES, entry_key(id), json_bytes(stored)?));
    }
    for rel in &state.relations {
        let key = Key::new()
            .str(&rel.entry_id)
            .str(&rel.relation)
            .str(&rel.target_id)
            .into_bytes();
        rows.push((T_RELATIONS, key, json_bytes(rel)?));
    }
    for link in &state.entity_links {
        let key = Key::new()
            .str(&link.entity_tag)
            .str(&link.entry_id)
            .into_bytes();
        rows.push((T_ENTITY_LINKS, key, json_bytes(link)?));
    }
    for (id, lesson) in &state.lessons {
        rows.push((T_LESSONS, entry_key(id), json_bytes(lesson)?));
    }
    Ok(rows)
}

/// Expected per-table counts of the healed legacy state.
fn expected_counts(state: &MemoryDbState) -> BTreeMap<String, usize> {
    use super::api::{T_ENTITY_LINKS, T_ENTRIES, T_LESSONS, T_RELATIONS};
    let mut counts = BTreeMap::new();
    counts.insert(T_ENTRIES.to_owned(), state.entries.len());
    counts.insert(T_RELATIONS.to_owned(), state.relations.len());
    counts.insert(T_ENTITY_LINKS.to_owned(), state.entity_links.len());
    counts.insert(T_LESSONS.to_owned(), state.lessons.len());
    counts
}

/// Rename the legacy file onto its backup path (best-effort).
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
            "memory migration done but renaming {} onto {} failed: {e}",
            legacy_path.display(),
            backup.display()
        );
    }
}

/// Run the migration copy for one legacy file at `legacy_path`.
fn migrate_legacy(db: &Db, legacy_path: &Path) -> Result<()> {
    let backup = free_backup_path(legacy_path);
    copy_and_sync(legacy_path, &backup)?;
    let bytes = std::fs::read(legacy_path).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "read legacy memory file {} ({}): {e}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        // A 0-byte/whitespace-only file holds no data: back it up
        // like any legacy file and start the fresh db (only
        // non-empty unparseable content fails closed).
        tracing::warn!(
            "legacy memory file {} is empty; backed up to {} and a fresh cortexdb store started",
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
            "legacy SQLite memory file {} is not imported (no SQLite importer); {}; \
             refusing to start fresh over existing data — move the file aside to start an empty store",
            legacy_path.display(),
            backup_note(&backup)
        )));
    }
    let Some(payload) = bytes.strip_prefix(FILE_HEADER) else {
        return Err(PrimeCortexError::Storage(format!(
            "unrecognized legacy memory file {} ({}); refusing to start fresh over existing data",
            legacy_path.display(),
            backup_note(&backup)
        )));
    };
    let mut state: MemoryDbState = serde_json::from_slice(payload).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "parse legacy memory state in {} ({}): {e}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    cleanup_state(&mut state);
    // Seq counter must sit past every migrated row.
    let max_seq = state.entries.values().map(|s| s.seq).max();
    if let Some(max_seq) = max_seq
        && state.next_seq <= max_seq
    {
        state.next_seq = max_seq.saturating_add(1);
    }
    let counts = expected_counts(&state);
    write_marker(
        db,
        &MigrationMarker {
            source_header: "PCMEM01".to_owned(),
            phase: "copying".to_owned(),
            counts: counts.clone(),
        },
    )?;
    let counter = SeqCounter {
        next_seq: state.next_seq,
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
    db.write(|tx| tx.put_json(T_COUNTERS, COUNTERS_KEY, &counter))
        .map_err(db_err)?;
    super::migrate_verify::verify_migration(db, &state, &counts).map_err(|reason| {
        PrimeCortexError::Storage(format!(
            "memory migration verification failed ({reason}); legacy file {} left in place, {}",
            legacy_path.display(),
            backup_note(&backup)
        ))
    })?;
    write_marker(
        db,
        &MigrationMarker {
            source_header: "PCMEM01".to_owned(),
            phase: "done".to_owned(),
            counts,
        },
    )?;
    finish_rename(legacy_path, &backup);
    Ok(())
}
