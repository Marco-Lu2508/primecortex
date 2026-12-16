// T40-C lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! E20: public read-only open (`Options::read_only`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Error, IndexDef, Options, TableDef};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx5-ro-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ro_options() -> Options {
    Options::default().read_only(true)
}

/// Full byte snapshot of every file in `dir` (name -> bytes) for
/// before/after mutation checks.
fn snapshot_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_file() {
            out.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap(),
            );
        }
    }
    out
}

fn assert_unsupported<T: std::fmt::Debug>(result: primecortex_db::Result<T>, what: &str) {
    match result {
        Err(Error::Unsupported(_)) => {}
        other => panic!("{what} on a read-only handle must be Unsupported, got {other:?}"),
    }
}

#[test]
fn two_readonly_opens_alongside_writer_and_catch_up() {
    let dir = temp_dir("coexist");
    let writer = Db::open(&dir, Options::default()).unwrap();
    writer.put("t", b"k1", b"before").unwrap();
    let ro1 = Db::open(&dir, ro_options()).unwrap();
    let ro2 = Db::open(&dir, ro_options()).unwrap();
    assert_eq!(ro1.get("t", b"k1").unwrap(), Some(b"before".to_vec()));
    assert_eq!(ro2.get("t", b"k1").unwrap(), Some(b"before".to_vec()));
    // A writer commit after the read-only opens becomes visible
    // through catch-up (published head), with no reopen.
    writer.put("t", b"k1", b"after").unwrap();
    writer.put("t", b"k2", b"new").unwrap();
    assert_eq!(ro1.get("t", b"k1").unwrap(), Some(b"after".to_vec()));
    assert_eq!(ro2.get("t", b"k2").unwrap(), Some(b"new".to_vec()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writes_on_readonly_handle_are_unsupported() {
    let dir = temp_dir("writes");
    let writer = Db::open(&dir, Options::default()).unwrap();
    writer
        .define(TableDef::new("t").with_index(IndexDef::new("byv", |v: &[u8]| vec![v.to_vec()])))
        .unwrap();
    writer.put("t", b"k1", b"v1").unwrap();
    let ro = Db::open(&dir, ro_options()).unwrap();
    assert_unsupported(ro.put("t", b"k2", b"v2"), "put");
    assert_unsupported(ro.delete("t", b"k1"), "delete");
    assert_unsupported(ro.delete_prefix("t", b"k"), "delete_prefix");
    assert_unsupported(
        ro.write(|tx| tx.put("t", b"k3", b"v3")),
        "write closure put",
    );
    assert_unsupported(ro.flush(), "flush");
    assert_unsupported(ro.snapshot(), "snapshot");
    assert_unsupported(ro.compact(), "compact");
    assert_unsupported(ro.define(TableDef::new("brand_new")), "define new table");
    // The stored data is untouched by every refused write.
    assert_eq!(ro.get("t", b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(writer.get("t", b"k2").unwrap(), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn define_existing_table_and_index_scan_work_readonly() {
    let dir = temp_dir("define");
    let writer = Db::open(&dir, Options::default()).unwrap();
    let def = || TableDef::new("t").with_index(IndexDef::new("byv", |v: &[u8]| vec![v.to_vec()]));
    writer.define(def()).unwrap();
    writer.put("t", b"k1", b"apple").unwrap();
    writer.put("t", b"k2", b"apricot").unwrap();
    drop(writer);
    let ro = Db::open(&dir, ro_options()).unwrap();
    // Registration (no table creation) must work so index queries
    // are available on a read-only handle.
    ro.define(def()).unwrap();
    let hits = ro.index_scan("t", "byv", b"ap").unwrap();
    assert_eq!(hits.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn readonly_open_of_torn_tail_modifies_no_file() {
    let dir = temp_dir("torn");
    let logical_end;
    {
        // Small segments keep the fixture files tiny.
        let writer = Db::open(&dir, Options::default().segment_bytes(4096)).unwrap();
        writer.put("t", b"k1", b"committed-1").unwrap();
        writer.put("t", b"k2", b"committed-2").unwrap();
        logical_end = writer.stats().unwrap().active_segment_bytes;
    }
    // Simulate a crashed append: a partial frame at the logical
    // end of the active segment (magic + bogus length, truncated).
    let seg_path = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".log"))
        })
        .expect("segment file");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&seg_path)
            .unwrap();
        f.seek(SeekFrom::Start(logical_end)).unwrap();
        f.write_all(b"CDB1\xff\xff\xff\xffpartial").unwrap();
        f.sync_all().unwrap();
    }
    let before = snapshot_files(&dir);
    let ro = Db::open(&dir, ro_options()).unwrap();
    // Committed rows survive; the torn frame is invisible.
    assert_eq!(ro.get("t", b"k1").unwrap(), Some(b"committed-1".to_vec()));
    assert_eq!(ro.get("t", b"k2").unwrap(), Some(b"committed-2".to_vec()));
    assert_eq!(
        snapshot_files(&dir),
        before,
        "read-only open must not modify any file"
    );
    drop(ro);
    // The next writer open performs the truncation (recovery
    // stays with the exclusive-lock open), and data is intact.
    let writer = Db::open(&dir, Options::default().segment_bytes(4096)).unwrap();
    assert_eq!(
        writer.get("t", b"k1").unwrap(),
        Some(b"committed-1".to_vec())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn readonly_open_missing_dir_or_lock_creates_nothing() {
    let dir = temp_dir("missing");
    let missing = dir.join("no-such-db");
    assert!(Db::open(&missing, ro_options()).is_err());
    assert!(!missing.exists(), "read-only open must not create the dir");
    // A real database with its LOCK removed: read-only open fails
    // and does not recreate the lock file.
    let dbdir = dir.join("real");
    {
        let writer = Db::open(&dbdir, Options::default()).unwrap();
        writer.put("t", b"k", b"v").unwrap();
    }
    std::fs::remove_file(dbdir.join("LOCK")).unwrap();
    assert!(Db::open(&dbdir, ro_options()).is_err());
    assert!(
        !dbdir.join("LOCK").exists(),
        "read-only open must not create LOCK"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
