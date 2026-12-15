// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Basic engine behaviour: CRUD, closures, scans, indexes, typed layer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use primecortex_db::maintainer::Maintainer;
use primecortex_db::{
    Db, Durability, Error, FtsDef, FtsMode, IndexDef, Key, Options, Table, TableDef,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx1-db-basic-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &PathBuf) {
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn put_get_delete_and_reopen() {
    let dir = temp_dir("crud");
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.put("t", b"k1", b"v1").unwrap();
        db.put("t", b"k2", b"v2").unwrap();
        assert_eq!(db.get("t", b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(db.get("t", b"missing").unwrap(), None);
        assert!(db.delete("t", b"k1").unwrap());
        assert!(!db.delete("t", b"k1").unwrap());
        assert_eq!(db.get("t", b"k1").unwrap(), None);
        // Other tables are isolated.
        assert_eq!(db.get("other", b"k2").unwrap(), None);
        db.put("other", b"k2", b"other-v2").unwrap();
        assert_eq!(db.get("other", b"k2").unwrap(), Some(b"other-v2".to_vec()));
        assert_eq!(db.get("t", b"k2").unwrap(), Some(b"v2".to_vec()));
    }
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        assert_eq!(db.get("t", b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(db.get("t", b"k1").unwrap(), None);
        assert_eq!(db.get("other", b"k2").unwrap(), Some(b"other-v2".to_vec()));
    }
    cleanup(&dir);
}

#[test]
fn write_closure_semantics() {
    let dir = temp_dir("closure");
    let db = Db::open(&dir, Options::default()).unwrap();
    // Read-modify-write inside one closure; tx.get sees own writes.
    for expected in 1..=5u64 {
        let n = db
            .write(|tx| {
                let cur = tx
                    .get("counters", b"n")?
                    .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()))
                    .unwrap_or(0);
                tx.put("counters", b"n", &(cur + 1).to_le_bytes())?;
                assert_eq!(
                    tx.get("counters", b"n")?.unwrap(),
                    (cur + 1).to_le_bytes().to_vec()
                );
                Ok(cur + 1)
            })
            .unwrap();
        assert_eq!(n, expected);
    }
    // Closure error aborts the whole transaction.
    let aborted: Result<(), Error> = db.write(|tx| {
        tx.put("counters", b"n", &999u64.to_le_bytes())?;
        tx.put("counters", b"junk", b"x")?;
        Err(Error::Codec("abort please".into()))
    });
    assert!(aborted.is_err());
    assert_eq!(
        db.get("counters", b"n").unwrap(),
        Some(5u64.to_le_bytes().to_vec())
    );
    assert_eq!(db.get("counters", b"junk").unwrap(), None);
    cleanup(&dir);
}

#[test]
fn scans_and_prefixes() {
    let dir = temp_dir("scans");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.write(|tx| {
        for i in 0..10u64 {
            tx.put(
                "msgs",
                &Key::new().str("sess1").u64(i).into_bytes(),
                format!("m{i}").as_bytes(),
            )?;
        }
        tx.put("msgs", &Key::new().str("sess2").u64(0).into_bytes(), b"x")?;
        Ok(())
    })
    .unwrap();

    let prefix = Key::new().str("sess1").into_bytes();
    let rows = db.scan_prefix("msgs", &prefix).unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0].1, b"m0".to_vec());
    assert_eq!(rows[9].1, b"m9".to_vec());
    assert_eq!(db.count_prefix("msgs", &prefix).unwrap(), 10);

    let rev = db.scan_rev("msgs", &prefix).unwrap();
    assert_eq!(rev.len(), 10);
    assert_eq!(rev[0].1, b"m9".to_vec());

    let start = Key::new().str("sess1").u64(3).into_bytes();
    let end = Key::new().str("sess1").u64(6).into_bytes();
    let range = db.scan_range("msgs", &start, &end).unwrap();
    assert_eq!(range.len(), 3);
    assert_eq!(range[0].1, b"m3".to_vec());
    assert_eq!(range[2].1, b"m5".to_vec());

    // delete_prefix via closure and via convenience.
    let removed = db.delete_prefix("msgs", &prefix).unwrap();
    assert_eq!(removed, 10);
    assert_eq!(db.count_prefix("msgs", &prefix).unwrap(), 0);
    assert_eq!(db.scan_prefix("msgs", b"").unwrap().len(), 1);
    cleanup(&dir);
}

#[test]
fn large_values_and_rotation() {
    let dir = temp_dir("large");
    let opts = Options::default().segment_bytes(4096).inline_max(64);
    {
        let db = Db::open(&dir, opts.clone()).unwrap();
        // Values above inline_max are file-backed.
        let big = vec![b'x'; 5000];
        db.put("big", b"k", &big).unwrap();
        assert_eq!(db.get("big", b"k").unwrap(), Some(big.clone()));
        // Overwrite shrinks it; cache must not serve the stale bytes.
        db.put("big", b"k", b"small").unwrap();
        assert_eq!(db.get("big", b"k").unwrap(), Some(b"small".to_vec()));
        db.put("big", b"k", &big).unwrap();
        assert_eq!(db.get("big", b"k").unwrap(), Some(big));
        // Rotation: many small frames across several segments.
        for i in 0..300u64 {
            db.put("rows", format!("r{i:04}").as_bytes(), b"v1234567890")
                .unwrap();
        }
        let stats = db.stats().unwrap();
        assert!(stats.segments > 1, "expected rotation, got {stats:?}");
        assert!(stats.live_bytes > 0);
        assert_eq!(stats.keys, 303); // 300 rows + big k + __tables x2
    }
    {
        let db = Db::open(&dir, opts).unwrap();
        assert_eq!(db.get("big", b"k").unwrap().unwrap().len(), 5000);
        assert_eq!(db.scan_prefix("rows", b"r").unwrap().len(), 300);
    }
    cleanup(&dir);
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Note {
    title: String,
    pinned: bool,
}

#[test]
fn typed_table_json() {
    let dir = temp_dir("typed");
    let db = Db::open(&dir, Options::default()).unwrap();
    let notes: Table<Note> = Table::new(db.clone(), "notes").unwrap();
    notes
        .put(
            b"n1",
            &Note {
                title: "héllo".into(),
                pinned: true,
            },
        )
        .unwrap();
    notes
        .put(
            b"n2",
            &Note {
                title: "plain".into(),
                pinned: false,
            },
        )
        .unwrap();
    assert_eq!(
        notes.get(b"n1").unwrap(),
        Some(Note {
            title: "héllo".into(),
            pinned: true
        })
    );
    let rows = notes.scan_prefix(b"n").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, b"n1".to_vec());
    assert_eq!(notes.count_prefix(b"n").unwrap(), 2);
    assert!(notes.delete(b"n2").unwrap());
    let db2 = Db::open(&dir, Options::default()).unwrap();
    let notes2: Table<Note> = Table::new(db2, "notes").unwrap();
    assert_eq!(notes2.get(b"n1").unwrap().unwrap().title, "héllo");
    cleanup(&dir);
}

fn kind_index(value: &[u8]) -> Vec<Vec<u8>> {
    let parsed: serde_json::Value = serde_json::from_slice(value).unwrap_or_default();
    match parsed.get("kind").and_then(|v| v.as_str()) {
        Some(kind) => vec![kind.as_bytes().to_vec()],
        None => Vec::new(),
    }
}

#[test]
fn secondary_index() {
    let dir = temp_dir("index");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(TableDef::new("items").with_index(IndexDef::new("by_kind", kind_index)))
        .unwrap();
    let put_item = |key: &str, kind: &str| {
        let value = format!("{{\"kind\":\"{kind}\",\"name\":\"{key}\"}}");
        db.put("items", key.as_bytes(), value.as_bytes()).unwrap();
    };
    put_item("a", "fruit");
    put_item("b", "veg");
    put_item("c", "fruit");

    let fruits = db.index_scan("items", "by_kind", b"fruit").unwrap();
    let fruit_keys: Vec<&[u8]> = fruits.iter().map(|(k, _)| k.as_slice()).collect();
    assert_eq!(fruit_keys, vec![b"a".as_slice(), b"c".as_slice()]);

    // Update moves the entry between index buckets.
    put_item("a", "veg");
    let fruits = db.index_scan("items", "by_kind", b"fruit").unwrap();
    assert_eq!(fruits.len(), 1);
    assert_eq!(fruits[0].0, b"c".to_vec());
    let vegs = db.index_scan("items", "by_kind", b"veg").unwrap();
    assert_eq!(vegs.len(), 2);

    // Delete removes it; unknown index errors.
    assert!(db.delete("items", b"c").unwrap());
    assert_eq!(
        db.index_scan("items", "by_kind", b"fruit").unwrap().len(),
        0
    );
    assert!(matches!(
        db.index_scan("items", "nope", b""),
        Err(Error::IndexNotFound(_))
    ));

    // Index survives reopen after define.
    drop(db);
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(TableDef::new("items").with_index(IndexDef::new("by_kind", kind_index)))
        .unwrap();
    assert_eq!(db.index_scan("items", "by_kind", b"veg").unwrap().len(), 2);
    cleanup(&dir);
}

#[derive(Default)]
struct Recording {
    events: Mutex<Vec<String>>,
}

impl Maintainer for Recording {
    fn on_put(&self, table: &str, key: &[u8], old: Option<&[u8]>, new: &[u8]) {
        self.events.lock().unwrap().push(format!(
            "put {table} {} old={} new={}",
            String::from_utf8_lossy(key),
            old.map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_else(|| "<none>".into()),
            String::from_utf8_lossy(new)
        ));
    }

    fn on_delete(&self, table: &str, key: &[u8], _old: &[u8]) {
        self.events
            .lock()
            .unwrap()
            .push(format!("del {table} {}", String::from_utf8_lossy(key)));
    }

    fn rebuild(&self, table: &str, iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + Send>) {
        let n = iter.count();
        self.events
            .lock()
            .unwrap()
            .push(format!("rebuild {table} {n}"));
    }
}

#[test]
fn custom_maintainer_events_and_rebuild() {
    let dir = temp_dir("maintainer");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.put("log", b"a", b"1").unwrap();
    db.put("log", b"b", b"2").unwrap();
    let recording = Arc::new(Recording::default());
    db.add_maintainer("log", recording.clone()).unwrap();
    db.put("log", b"a", b"1b").unwrap();
    db.delete("log", b"b").unwrap();
    db.write(|tx| {
        tx.put("log", b"c", b"3")?;
        tx.delete_prefix("log", b"c")?;
        Ok(())
    })
    .unwrap();
    let events = recording.events.lock().unwrap().clone();
    assert_eq!(events[0], "rebuild log 2");
    assert!(events.iter().any(|e| e == "put log a old=1 new=1b"));
    assert!(events.iter().any(|e| e == "del log b"));
    assert!(events.iter().any(|e| e == "put log c old=<none> new=3"));
    assert!(events.iter().any(|e| e == "del log c"));
    cleanup(&dir);
}

#[test]
fn flush_backup_and_full_durability() {
    let dir = temp_dir("backup");
    let backup_dir = temp_dir("backup-target");
    let db = Db::open(&dir, Options::default().durability(Durability::Full)).unwrap();
    db.put("t", b"k", b"v").unwrap();
    db.flush().unwrap();
    db.backup_to(&backup_dir).unwrap();
    let restored = Db::open(&backup_dir, Options::default()).unwrap();
    assert_eq!(restored.get("t", b"k").unwrap(), Some(b"v".to_vec()));
    // Second backup into a populated target is refused.
    assert!(db.backup_to(&backup_dir).is_err());
    cleanup(&dir);
    cleanup(&backup_dir);
}

#[test]
fn invalid_names_and_no_catchup() {
    let dir = temp_dir("names");
    let db = Db::open(&dir, Options::default().read_catch_up(false)).unwrap();
    assert!(matches!(
        db.put("__tables", b"k", b"v"),
        Err(Error::InvalidTable(_))
    ));
    assert!(matches!(
        db.put("", b"k", b"v"),
        Err(Error::InvalidTable(_))
    ));
    // read_catch_up=false still sees own writes.
    db.put("t", b"k", b"v").unwrap();
    assert_eq!(db.get("t", b"k").unwrap(), Some(b"v".to_vec()));
    // Snapshot and compaction are implemented (T1B): both succeed
    // and keep the written value readable.
    db.snapshot().unwrap();
    db.compact().unwrap();
    assert_eq!(db.get("t", b"k").unwrap(), Some(b"v".to_vec()));
    cleanup(&dir);
}

#[test]
fn threaded_writers_group_commit() {
    let dir = temp_dir("threads");
    let db = Db::open(&dir, Options::default().durability(Durability::Full)).unwrap();
    db.put("counters", b"n", &0u64.to_le_bytes()).unwrap();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let db = db.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..100 {
                db.write(|tx| {
                    let cur = tx
                        .get("counters", b"n")?
                        .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()))
                        .unwrap_or(0);
                    tx.put("counters", b"n", &(cur + 1).to_le_bytes())
                })
                .unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(
        db.get("counters", b"n").unwrap(),
        Some(800u64.to_le_bytes().to_vec())
    );
    cleanup(&dir);
}

#[test]
fn scan_range_inverted_bounds_is_empty_not_panic() {
    // DB-4: start > end (non-empty) must not panic in BTreeMap::range.
    let dir = temp_dir("range-inverted");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.put("t", b"m", b"v").unwrap();
    assert_eq!(db.scan_range("t", b"z", b"a").unwrap(), Vec::new());
    assert_eq!(db.scan_range("t", b"m", b"m").unwrap(), Vec::new());
    assert_eq!(db.scan_range("t", b"a", b"z").unwrap().len(), 1);
    cleanup(&dir);
}

#[test]
fn typed_table_new_preserves_registered_fts() {
    // DB-9: Table::new must ensure the table row only, not define an
    // empty def that drops the registered FTS/index definitions.
    let dir = temp_dir("table-new-fts");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(
        TableDef::new("docs")
            .with_fts(FtsDef::new(|v: &[u8]| String::from_utf8_lossy(v).into_owned())),
    )
    .unwrap();
    db.put("docs", b"d1", b"silver balloon").unwrap();
    assert_eq!(
        db.search_text("docs", "silver", FtsMode::Or, None, 10)
            .unwrap()
            .len(),
        1
    );
    let _typed: Table<serde_json::Value> = Table::new(db.clone(), "docs").unwrap();
    let hits = db
        .search_text("docs", "silver", FtsMode::Or, None, 10)
        .unwrap();
    assert_eq!(hits.len(), 1, "FTS registration survived Table::new");
    cleanup(&dir);
}

#[test]
fn manifest_trash_traversal_is_rejected_and_victim_survives() {
    // DB-10: a CRC-valid crafted MANIFEST naming ../victim in trash
    // must be rejected at parse, never followed outside the db dir.
    let dir = temp_dir("manifest-traversal");
    let db_dir = dir.join("db");
    let victim = dir.join("victim");
    std::fs::write(&victim, b"keep me").unwrap();
    let segments: Vec<String> = {
        let db = Db::open(&db_dir, Options::default()).unwrap();
        db.put("t", b"k", b"v").unwrap();
        let m = db.stats().unwrap();
        drop(m);
        // Recover the segment list from the on-disk manifest via a
        // fresh load would need internals; list seg files instead.
        let mut names: Vec<String> = std::fs::read_dir(&db_dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.ok()?.file_name().to_string_lossy().into_owned();
                name.starts_with("seg-").then_some(name)
            })
            .collect();
        names.sort();
        names
    };
    let crafted = primecortex_db::manifest::Manifest {
        format_version: primecortex_db::options::FORMAT_VERSION,
        generation: 1,
        segments,
        snapshot: None,
        trash: vec!["../victim".to_string()],
    };
    crafted.store(&db_dir, None).unwrap();
    let opened = Db::open(&db_dir, Options::default());
    assert!(opened.is_err(), "crafted manifest must be rejected");
    drop(opened);
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    cleanup(&dir);
}

#[cfg(unix)]
#[test]
fn lock_file_mode_is_owner_only() {
    // E19 residue: LOCK created/tightened to 0600 like other db files.
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("lock-mode");
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");
    std::fs::write(&lock_path, b"").unwrap();
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let db = Db::open(&dir, Options::default()).unwrap();
    db.put("t", b"k", b"v").unwrap();
    let mode = std::fs::metadata(&lock_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "LOCK mode {mode:o}");
    cleanup(&dir);
}
