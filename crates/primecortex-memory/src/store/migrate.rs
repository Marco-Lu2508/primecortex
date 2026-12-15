//! Open + resumable migration from a legacy `PCMEM01` document.
//! Same algorithm as the session store: backup copy + sync, parse,
//! `__migration` marker `copying`, 5_000-row idempotent batches,
//! verify counts/spot equality/counters, marker `done`, rename the
//! legacy file onto the backup. SQLite-header files keep their
//! backup and start fresh (no importer in this task).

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

/// Copy `src` to `dst` and `sync_all` the backup file.
fn copy_and_sync(src: &Path, dst: &Path) -> Result<()> {
    std::fs::copy(src, dst).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "back up {} to {}: {e}",
            src.display(),
            dst.display()
        ))
    })?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(dst)
        .map_err(|e| PrimeCortexError::Storage(format!("open backup {}: {e}", dst.display())))?;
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

/// Legacy `.sqlite.bak` path helper (pre-CortexDB backup name),
/// kept for tests that pin the old name.
pub(crate) fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".sqlite.bak");
    PathBuf::from(name)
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
    if bytes.starts_with(b"SQLite format 3\0") {
        tracing::warn!(
            "legacy SQLite memory file {} not imported (no SQLite importer); \
             bytes preserved at {} and a fresh cortexdb store started",
            legacy_path.display(),
            backup.display()
        );
        write_marker(
            db,
            &MigrationMarker {
                source_header: "sqlite".to_owned(),
                phase: "done".to_owned(),
                counts: BTreeMap::new(),
            },
        )?;
        finish_rename(legacy_path, &backup);
        return Ok(());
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
    verify_migration(db, &state, &counts).map_err(|reason| {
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

/// Verify the copied db: per-table counts, spot equality of
/// first/last entry rows, and the seq counter past every row.
fn verify_migration(
    db: &Db,
    state: &MemoryDbState,
    counts: &BTreeMap<String, usize>,
) -> std::result::Result<(), String> {
    use super::api::{T_ENTITY_LINKS, T_ENTRIES, T_LESSONS, T_RELATIONS};
    for (table, expected) in counts {
        let actual = db.count_prefix(table, b"").map_err(|e| e.to_string())?;
        if actual != *expected {
            return Err(format!("table {table} count {actual} != legacy {expected}"));
        }
    }
    if let (Some((first_id, first)), Some((last_id, last))) = (
        state.entries.first_key_value(),
        state.entries.last_key_value(),
    ) {
        for (id, stored) in [(first_id, first), (last_id, last)] {
            let bytes = db
                .get(T_ENTRIES, &entry_key(id))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("missing migrated entry {id}"))?;
            let migrated: super::state::StoredMemoryEntry =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if migrated != *stored {
                return Err(format!("entry spot mismatch for {id}"));
            }
        }
    }
    // First/last keys of the remaining tables.
    let spot = |table: &str, keys: Vec<Vec<u8>>| -> std::result::Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let rows = db.scan_prefix(table, b"").map_err(|e| e.to_string())?;
        let first = rows.first().map(|(k, _)| k.clone());
        let last = rows.last().map(|(k, _)| k.clone());
        if first.as_ref() != keys.first() || last.as_ref() != keys.last() {
            return Err(format!("{table} first/last key mismatch"));
        }
        Ok(())
    };
    spot(
        T_RELATIONS,
        state
            .relations
            .iter()
            .map(|r| {
                Key::new()
                    .str(&r.entry_id)
                    .str(&r.relation)
                    .str(&r.target_id)
                    .into_bytes()
            })
            .collect(),
    )?;
    spot(
        T_ENTITY_LINKS,
        state
            .entity_links
            .iter()
            .map(|l| Key::new().str(&l.entity_tag).str(&l.entry_id).into_bytes())
            .collect(),
    )?;
    spot(
        T_LESSONS,
        state.lessons.keys().map(|id| entry_key(id)).collect(),
    )?;
    let counter_bytes = db
        .get(T_COUNTERS, COUNTERS_KEY)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing seq counter after migration".to_string())?;
    let counter: SeqCounter = serde_json::from_slice(&counter_bytes).map_err(|e| e.to_string())?;
    if let Some(max_seq) = state.entries.values().map(|s| s.seq).max()
        && counter.next_seq <= max_seq
    {
        return Err("seq counter not past max entry seq".to_owned());
    }
    Ok(())
}
