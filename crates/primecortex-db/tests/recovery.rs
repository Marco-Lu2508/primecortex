// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Recovery: torn tails at every offset, mid-log corruption, repair
//! mode, and IoHook-driven faults (failed sync/write/rename).

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use primecortex_db::{Db, Durability, Error, IoHook, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pcx1-db-recovery-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn segment_path(dir: &Path) -> PathBuf {
    // Single-segment fixture: the first (only) seg-*.log file.
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.starts_with("seg-").then_some(name)
        })
        .collect();
    names.sort();
    dir.join(names.into_iter().next().expect("a segment exists"))
}

/// Commit keys k1..=n in separate transactions; return segment lengths
/// before the last transaction and after it.
fn build_fixture(dir: &Path, n: u64) -> (u64, u64) {
    let db = Db::open(dir, Options::default()).unwrap();
    let mut before_last = 0u64;
    for i in 1..=n {
        if i == n {
            // Logical segment end (files are preallocated since T1F;
            // physical length no longer tracks appended frames).
            before_last = db.stats().unwrap().active_segment_bytes;
        }
        db.put(
            "t",
            format!("k{i}").as_bytes(),
            format!("value-{i}").as_bytes(),
        )
        .unwrap();
    }
    let after = db.stats().unwrap().active_segment_bytes;
    (before_last, after)
}

fn copy_db(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
    }
}

fn assert_prefix_state(db: &Db, present_up_to: u64, absent_from: u64) {
    for i in 1..=present_up_to {
        assert_eq!(
            db.get("t", format!("k{i}").as_bytes()).unwrap(),
            Some(format!("value-{i}").into_bytes()),
            "k{i} should be present"
        );
    }
    for i in absent_from..=absent_from {
        assert_eq!(
            db.get("t", format!("k{i}").as_bytes()).unwrap(),
            None,
            "k{i} should be absent"
        );
    }
}

#[test]
fn truncate_last_frame_at_every_offset() {
    let dir = temp_dir("trunc");
    let (start, end) = build_fixture(&dir, 5);
    assert!(end > start);
    for off in start..end {
        let copy = temp_dir(&format!("trunc-copy-{off}"));
        copy_db(&dir, &copy);
        let seg = segment_path(&copy);
        let file = std::fs::OpenOptions::new().write(true).open(&seg).unwrap();
        file.set_len(off).unwrap();
        drop(file);
        let db = Db::open(&copy, Options::default())
            .unwrap_or_else(|e| panic!("offset {off}: open failed: {e:?}"));
        assert_prefix_state(&db, 4, 5);
        drop(db);
        cleanup(&copy);
    }
    cleanup(&dir);
}

#[test]
fn bit_flip_in_middle_frame_is_corruption() {
    let dir = temp_dir("flip");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.put("t", b"k1", b"value-1").unwrap();
    let frame2_start = db.stats().unwrap().active_segment_bytes;
    db.put("t", b"k2", b"value-2").unwrap();
    db.put("t", b"k3", b"value-3").unwrap();
    drop(db);

    let seg = segment_path(&dir);
    let mut bytes = std::fs::read(&seg).unwrap();
    bytes[(frame2_start + HEADER) as usize] ^= 0xFF;
    std::fs::write(&seg, &bytes).unwrap();

    let err = Db::open(&dir, Options::default()).unwrap_err();
    assert!(
        matches!(err, Error::Corruption { offset, .. } if offset == frame2_start),
        "expected Corruption at {frame2_start}, got {err:?}"
    );
    cleanup(&dir);
}

const HEADER: u64 = 12;

#[test]
fn repair_truncates_and_reports() {
    let dir = temp_dir("repair");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.put("t", b"k1", b"value-1").unwrap();
    let frame2_start = db.stats().unwrap().active_segment_bytes;
    db.put("t", b"k2", b"value-2").unwrap();
    db.put("t", b"k3", b"value-3").unwrap();
    drop(db);

    let seg = segment_path(&dir);
    let mut bytes = std::fs::read(&seg).unwrap();
    bytes[(frame2_start + HEADER) as usize] ^= 0xFF;
    std::fs::write(&seg, &bytes).unwrap();
    let full_len = bytes.len() as u64;

    let db = Db::open(&dir, Options::default().repair(true)).unwrap();
    assert_prefix_state(&db, 1, 2);
    assert_eq!(db.get("t", b"k3").unwrap(), None);
    let stats = db.stats().unwrap();
    assert_eq!(stats.repaired_bytes, full_len - frame2_start);
    assert_eq!(
        std::fs::metadata(segment_path(&dir)).unwrap().len(),
        frame2_start
    );
    drop(db);
    // Repaired database reopens cleanly without repair mode.
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_prefix_state(&db, 1, 2);
    cleanup(&dir);
}

#[test]
fn torn_garbage_tail_truncates_on_open() {
    let dir = temp_dir("garbage");
    let (_before, valid_len) = build_fixture(&dir, 3);
    let seg = segment_path(&dir);
    {
        // Positioned junk at the logical end (writers never append
        // through O_APPEND since preallocation): a torn partial
        // frame where the next frame would have landed.
        let mut file = std::fs::OpenOptions::new().write(true).open(&seg).unwrap();
        file.seek(SeekFrom::Start(valid_len)).unwrap();
        file.write_all(b"junkjunkjunk").unwrap();
    }
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_prefix_state(&db, 3, 4);
    assert_eq!(std::fs::metadata(&seg).unwrap().len(), valid_len);
    cleanup(&dir);
}

/// Fault hook: fails syncs / writes / renames while armed.
#[derive(Default)]
struct Faults {
    fail_sync: AtomicBool,
    fail_write_partial: AtomicBool,
    fail_rename: AtomicBool,
}

impl IoHook for Faults {
    fn on_write(&self, segment: &Path, offset: u64, data: &[u8]) -> Option<std::io::Result<()>> {
        if self.fail_write_partial.load(Ordering::SeqCst) {
            // Simulate a torn write: half the frame lands, then failure.
            let mut file = std::fs::OpenOptions::new().write(true).open(segment).ok()?;
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.write_all(&data[..data.len() / 2]).ok()?;
            return Some(Err(std::io::Error::other("injected partial write")));
        }
        None
    }

    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    }

    fn on_rename(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        if self.fail_rename.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected rename failure"));
        }
        Ok(())
    }
}

#[test]
fn hook_failed_sync_rolls_back_group() {
    let dir = temp_dir("syncfault");
    let faults = Arc::new(Faults::default());
    let opts = Options::default()
        .durability(Durability::Full)
        .io_hook(faults.clone());
    let db = Db::open(&dir, opts.clone()).unwrap();
    db.put("t", b"base", b"yes").unwrap();

    faults.fail_sync.store(true, Ordering::SeqCst);
    let seg_len_before = std::fs::metadata(segment_path(&dir)).unwrap().len();
    let result = db.put("t", b"new", b"nope");
    assert!(result.is_err(), "put must fail when sync fails");
    // All-or-nothing: nothing applied, log truncated back.
    assert_eq!(db.get("t", b"new").unwrap(), None);
    assert_eq!(db.get("t", b"base").unwrap(), Some(b"yes".to_vec()));
    assert_eq!(
        std::fs::metadata(segment_path(&dir)).unwrap().len(),
        seg_len_before
    );

    faults.fail_sync.store(false, Ordering::SeqCst);
    db.put("t", b"after", b"ok").unwrap();
    drop(db);
    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.get("t", b"base").unwrap(), Some(b"yes".to_vec()));
    assert_eq!(db.get("t", b"new").unwrap(), None);
    assert_eq!(db.get("t", b"after").unwrap(), Some(b"ok".to_vec()));
    cleanup(&dir);
}

#[test]
fn hook_partial_write_rolls_back_group() {
    let dir = temp_dir("writefault");
    let faults = Arc::new(Faults::default());
    let opts = Options::default().io_hook(faults.clone());
    let db = Db::open(&dir, opts.clone()).unwrap();
    db.put("t", b"base", b"yes").unwrap();

    faults.fail_write_partial.store(true, Ordering::SeqCst);
    let seg_len_before = std::fs::metadata(segment_path(&dir)).unwrap().len();
    let result = db.put("t", b"new", b"nope");
    assert!(result.is_err());
    assert_eq!(db.get("t", b"new").unwrap(), None);
    assert_eq!(
        std::fs::metadata(segment_path(&dir)).unwrap().len(),
        seg_len_before,
        "torn bytes must be truncated back to the group start"
    );

    faults.fail_write_partial.store(false, Ordering::SeqCst);
    db.put("t", b"after", b"ok").unwrap();
    drop(db);
    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.get("t", b"base").unwrap(), Some(b"yes".to_vec()));
    assert_eq!(db.get("t", b"new").unwrap(), None);
    assert_eq!(db.get("t", b"after").unwrap(), Some(b"ok".to_vec()));
    cleanup(&dir);
}

#[test]
fn hook_failed_rename_during_rotation_rolls_back() {
    let dir = temp_dir("renamefault");
    let faults = Arc::new(Faults::default());
    let opts = Options::default()
        .segment_bytes(512)
        .io_hook(faults.clone());
    let db = Db::open(&dir, opts.clone()).unwrap();
    for i in 0..5u64 {
        db.put("t", format!("k{i}").as_bytes(), b"v1234567890")
            .unwrap();
    }
    faults.fail_rename.store(true, Ordering::SeqCst);
    // This put needs rotation (segment is near/full past 512 bytes) and
    // the manifest store during rotation fails -> put fails cleanly.
    let mut failed = false;
    for i in 100..140u64 {
        if db
            .put("t", format!("k{i}").as_bytes(), b"v1234567890")
            .is_err()
        {
            failed = true;
            break;
        }
    }
    assert!(failed, "a rotation put must surface the rename failure");
    faults.fail_rename.store(false, Ordering::SeqCst);
    drop(db);

    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.get("t", b"k0").unwrap(), Some(b"v1234567890".to_vec()));
    // Database still writable after recovery.
    db.put("t", b"resume", b"yes").unwrap();
    assert_eq!(db.get("t", b"resume").unwrap(), Some(b"yes".to_vec()));
    cleanup(&dir);
}

fn segment_paths(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            (name.starts_with("seg-") && name.ends_with(".log")).then_some(name)
        })
        .collect();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

/// Build a multi-segment fixture (hint files written at rotation)
/// and return the segment paths in replay order.
fn build_rotated_fixture(dir: &Path, keys: u64) -> Vec<PathBuf> {
    let opts = Options::default().segment_bytes(512);
    let db = Db::open(dir, opts).unwrap();
    for i in 0..keys {
        db.put(
            "t",
            format!("k{i:03}").as_bytes(),
            format!("value-{i:03}-padding").as_bytes(),
        )
        .unwrap();
    }
    drop(db);
    segment_paths(dir)
}

#[test]
fn verify_clean_database_passes() {
    let dir = temp_dir("verify-clean");
    let segs = build_rotated_fixture(&dir, 40);
    assert!(segs.len() >= 3, "fixture segments: {segs:?}");
    let db = Db::open(&dir, Options::default()).unwrap();
    let report = db.verify().unwrap();
    assert_eq!(report.first_corruption, None, "{report:?}");
    assert_eq!(report.segments_scanned, segs.len());
    assert!(report.frames_checked >= 40, "{report:?}");
    let total: u64 = segs
        .iter()
        .map(|p| {
            primecortex_db::segment::scan_frames(p, 0)
                .unwrap()
                .valid_len
        })
        .sum();
    assert_eq!(report.bytes_checked, total);
    cleanup(&dir);
}

#[test]
fn middle_damage_verify_and_repair() {
    let dir = temp_dir("middle-damage");
    let segs = build_rotated_fixture(&dir, 40);
    assert!(segs.len() >= 3, "fixture segments: {segs:?}");
    // Closed segments carry hint files (written at rotation).
    let has_hint = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().ends_with(".hint"));
    assert!(has_hint, "fixture should have hint files");

    // Damage the second segment in the middle.
    let victim = &segs[1];
    let victim_name = victim.file_name().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(victim).unwrap();
    let flip_at = bytes.len() / 2;
    bytes[flip_at] ^= 0xFF;
    std::fs::write(victim, &bytes).unwrap();

    // Lazy open still succeeds (hint path); verify() finds the
    // damage without modifying anything.
    let db = Db::open(&dir, Options::default()).unwrap();
    let report = db.verify().unwrap();
    let corruption = report
        .first_corruption
        .clone()
        .expect("verify must report the middle damage");
    assert_eq!(corruption.segment, victim_name);
    assert!(corruption.offset <= flip_at as u64, "{corruption:?}");
    drop(db);

    // Repair open scans the hint-covered segment, truncates at
    // the damage, drops later segments and counts the bytes.
    let db = Db::open(&dir, Options::default().repair(true)).unwrap();
    let stats = db.stats().unwrap();
    assert!(stats.repaired_bytes > 0, "{stats:?}");
    let after = db.verify().unwrap();
    assert_eq!(after.first_corruption, None, "{after:?}");
    // The first keys (first segment) survive; the last key (in a
    // later segment) is gone after truncation.
    assert_eq!(
        db.get("t", b"k000").unwrap(),
        Some(b"value-000-padding".to_vec())
    );
    assert_eq!(db.get("t", b"k039").unwrap(), None);
    drop(db);
    cleanup(&dir);
}

#[test]
fn repair_without_damage_reports_zero() {
    let dir = temp_dir("repair-clean");
    let _segs = build_rotated_fixture(&dir, 10);
    let db = Db::open(&dir, Options::default().repair(true)).unwrap();
    assert_eq!(db.stats().unwrap().repaired_bytes, 0);
    assert_eq!(
        db.get("t", b"k005").unwrap(),
        Some(b"value-005-padding".to_vec())
    );
    cleanup(&dir);
}

#[test]
fn preallocated_tail_opens_reads_and_appends_across_rotation() {
    let dir = temp_dir("prealloc");
    let opts = Options::default().segment_bytes(4096).auto_compact(false);
    {
        let db = Db::open(&dir, opts.clone()).unwrap();
        db.put("t", b"k0", b"v0").unwrap();
        // Physical size is the full preallocation from creation;
        // the logical end stays below it.
        assert_eq!(std::fs::metadata(segment_path(&dir)).unwrap().len(), 4096);
        let stats = db.stats().unwrap();
        assert!(stats.active_segment_bytes < 4096, "{stats:?}");
        assert!(stats.active_segment_bytes > 0, "{stats:?}");
    }
    {
        let db = Db::open(&dir, opts.clone()).unwrap();
        assert_eq!(db.get("t", b"k0").unwrap(), Some(b"v0".to_vec()));
        for i in 1..100u64 {
            db.put("t", format!("k{i:03}").as_bytes(), &[b'x'; 200])
                .unwrap();
        }
        assert!(db.stats().unwrap().segments >= 3);
    }
    // Closed segments keep their preallocated physical size.
    let names = segment_paths(&dir);
    assert_eq!(
        std::fs::metadata(&names[0]).unwrap().len(),
        4096,
        "closed segment physical size"
    );
    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.get("t", b"k0").unwrap(), Some(b"v0".to_vec()));
    assert_eq!(db.get("t", b"k099").unwrap(), Some(vec![b'x'; 200]));
    db.put("t", b"after", b"reopen-append").unwrap();
    drop(db);
    let db = Db::open(&dir, Options::default().segment_bytes(4096)).unwrap();
    assert_eq!(
        db.get("t", b"after").unwrap(),
        Some(b"reopen-append".to_vec())
    );
    cleanup(&dir);
}

#[test]
fn append_grown_old_format_db_opens_and_reads() {
    // Hand-crafted pre-T1F shape: append-grown segment (physical
    // length == logical end) plus manifest, built with the codec
    // frame helpers.
    use primecortex_db::codec::frame::{Op, encode_frame_into};
    let dir = temp_dir("oldformat");
    let ops = vec![
        Op::put(0, b"t".to_vec(), 1u64.to_le_bytes().to_vec()),
        Op::put(1, b"k1".to_vec(), b"v1".to_vec()),
    ];
    let mut buf: Vec<u8> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    encode_frame_into(&mut buf, &mut scratch, 1, &ops).unwrap();
    std::fs::write(dir.join("seg-000001-000001.log"), &buf).unwrap();
    primecortex_db::manifest::Manifest::fresh("seg-000001-000001.log".to_string())
        .store(&dir, None)
        .unwrap();
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(db.get("t", b"k1").unwrap(), Some(b"v1".to_vec()));
    db.put("t", b"k2", b"v2").unwrap();
    drop(db);
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(db.get("t", b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(db.get("t", b"k2").unwrap(), Some(b"v2".to_vec()));
    cleanup(&dir);
}

#[test]
fn closed_segment_mapped_read_detects_corruption() {
    // T1F item 3: closed segments are served from their mapping;
    // first-touch frame CRC over the mapped slice must still turn
    // damage into Corruption, never wrong bytes.
    let dir = temp_dir("mapped-crc");
    let segs = build_rotated_fixture(&dir, 40);
    assert!(segs.len() >= 3, "fixture segments: {segs:?}");
    let victim = &segs[1];
    let mut bytes = std::fs::read(victim).unwrap();
    let flip_at = bytes.len() / 2;
    bytes[flip_at] ^= 0xFF;
    std::fs::write(victim, &bytes).unwrap();
    drop(bytes);
    let db = Db::open(&dir, Options::default()).unwrap();
    let mut corruptions = 0u32;
    for i in 0..40u64 {
        let key = format!("k{i:03}");
        match db.get("t", key.as_bytes()) {
            Ok(Some(value)) => assert_eq!(
                value,
                format!("value-{i:03}-padding").into_bytes(),
                "key {key} must never read back wrong bytes"
            ),
            Ok(None) => panic!("key {key} silently missing after mapped corruption"),
            Err(Error::Corruption { .. }) => corruptions += 1,
            Err(other) => panic!("key {key}: unexpected error {other:?}"),
        }
    }
    assert!(corruptions >= 1, "mapped CRC detected no corruption");
    // The batch scan path reports the same corruption instead of
    // returning a partial/wrong row set.
    let scanned = db.scan_prefix("t", b"k");
    assert!(
        matches!(scanned, Err(Error::Corruption { .. })),
        "scan must surface corruption, got {scanned:?}"
    );
    cleanup(&dir);
}

#[cfg(unix)]
#[test]
fn created_files_are_0600_on_unix() {
    use std::os::unix::fs::MetadataExt;
    let dir = temp_dir("modes");
    let opts = Options::default().segment_bytes(1024).auto_compact(false);
    let db = Db::open(&dir, opts).unwrap();
    for i in 0..40u64 {
        db.put("t", format!("k{i:03}").as_bytes(), &[b'y'; 100])
            .unwrap();
    }
    db.snapshot().unwrap();
    drop(db);
    let mut checked = 0u32;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let relevant = name == "MANIFEST"
            || name == "COMMITSEQ"
            || (name.starts_with("seg-") && name.ends_with(".log"))
            || name.ends_with(".hint")
            || (name.starts_with("snap-") && name.ends_with(".idx"));
        if relevant {
            let mode = entry.metadata().unwrap().mode() & 0o777;
            assert_eq!(mode, 0o600, "file {name} mode {mode:o}");
            checked += 1;
        }
    }
    assert!(checked >= 4, "checked only {checked} files");
    cleanup(&dir);
}

/// IoHook for DB-5: while armed, the second sync fails (the final
/// sync of a rotation-spanning generation); every MANIFEST rename
/// records which segment files exist at that instant.
struct RollbackOrderHook {
    armed: AtomicBool,
    sync_calls: AtomicU64,
    manifest_renames: std::sync::Mutex<Vec<Vec<String>>>,
}

impl IoHook for RollbackOrderHook {
    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        if !self.armed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let n = self.sync_calls.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    }

    fn on_rename(&self, _from: &Path, to: &Path) -> std::io::Result<()> {
        if self.armed.load(Ordering::SeqCst)
            && to.file_name().map(|n| n == "MANIFEST").unwrap_or(false)
            && let Some(parent) = to.parent()
        {
            let mut names: Vec<String> = std::fs::read_dir(parent)
                .unwrap()
                .filter_map(|e| {
                    let name = e.ok()?.file_name().to_string_lossy().into_owned();
                    (name.starts_with("seg-") && name.ends_with(".log")).then_some(name)
                })
                .collect();
            names.sort();
            self.manifest_renames.lock().unwrap().push(names);
        }
        Ok(())
    }
}

#[test]
fn group_rollback_restores_manifest_before_deleting_created_segments() {
    // DB-5: at every instant during rollback the on-disk MANIFEST
    // must not list a deleted segment. The rollback MANIFEST store
    // must therefore be attempted while the created segment file
    // still exists (deletion only afterwards).
    let dir = temp_dir("rollback-order");
    let hook = Arc::new(RollbackOrderHook {
        armed: AtomicBool::new(false),
        sync_calls: AtomicU64::new(0),
        manifest_renames: std::sync::Mutex::new(Vec::new()),
    });
    let mut opts = Options::default()
        .segment_bytes(2048)
        .durability(Durability::Full)
        .auto_compact(false);
    opts.io_hook = Some(hook.clone());
    let db = Db::open(&dir, opts).unwrap();
    db.put("t", b"a", &vec![b'A'; 700]).unwrap();
    db.put("t", b"b", &vec![b'B'; 700]).unwrap();
    hook.armed.store(true, Ordering::SeqCst);
    // This put rotates to a new segment, then its final sync fails.
    let failed = db.put("t", b"c", &vec![b'C'; 700]);
    assert!(failed.is_err(), "sync failure must fail the write");
    hook.armed.store(false, Ordering::SeqCst);
    let renames = hook.manifest_renames.lock().unwrap().clone();
    assert!(
        renames.len() >= 2,
        "rotation store + rollback store expected, got {renames:?}"
    );
    let created = "seg-000001-000002.log";
    assert!(
        renames[0].iter().any(|n| n == created),
        "rotation store saw the created segment: {renames:?}"
    );
    assert!(
        renames.last().unwrap().iter().any(|n| n == created),
        "rollback manifest store must precede created-segment deletion: {renames:?}"
    );
    // The failed generation left no trace in the readable state.
    assert_eq!(db.get("t", b"a").unwrap(), Some(vec![b'A'; 700]));
    assert_eq!(db.get("t", b"c").unwrap(), None);
    db.put("t", b"d", &vec![b'D'; 700]).unwrap();
    drop(db);
    let db = Db::open(
        &dir,
        Options::default().segment_bytes(2048).auto_compact(false),
    )
    .unwrap();
    assert_eq!(db.get("t", b"a").unwrap(), Some(vec![b'A'; 700]));
    assert_eq!(db.get("t", b"c").unwrap(), None);
    assert_eq!(db.get("t", b"d").unwrap(), Some(vec![b'D'; 700]));
    cleanup(&dir);
}

/// One-shot rendezvous for IoHook pause tests: the hook marks entry
/// and blocks until the test releases it.
struct Gate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn enter_and_wait(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.0 = true;
        self.cv.notify_all();
        while !guard.1 {
            guard = self.cv.wait(guard).unwrap();
        }
    }

    fn wait_entered(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut guard = self.state.lock().unwrap();
        while !guard.0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
        }
        true
    }

    fn release(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 = true;
        self.cv.notify_all();
    }
}

/// IoHook that fails the first sync after arming, pausing at the
/// gate first so a peer handle can read mid-generation (DB-7).
struct SyncGateHook {
    armed_once: AtomicBool,
    gate: Arc<Gate>,
}

impl IoHook for SyncGateHook {
    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        if self.armed_once.swap(false, Ordering::SeqCst) {
            self.gate.enter_and_wait();
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    }
}

#[test]
fn seq_less_reader_never_applies_unsynced_phantom_frame() {
    // DB-7: with no COMMITSEQ head bounding the active segment, a
    // reader must not apply a frame the writer has written but not
    // yet synced. If that write then fails and rolls back (offset
    // reused for a different value), the phantom value must never
    // be served by the reader.
    let dir = temp_dir("phantom");
    let gate = Arc::new(Gate::new());
    let hook: Arc<SyncGateHook> = Arc::new(SyncGateHook {
        armed_once: AtomicBool::new(false),
        gate: gate.clone(),
    });
    let hook_dyn: Arc<dyn IoHook> = hook.clone();
    let writer_opts = Options::default()
        .durability(Durability::Full)
        .auto_compact(false)
        .io_hook(hook_dyn);
    let writer = Db::open(&dir, writer_opts).unwrap();
    let original = vec![b'O'; 600];
    writer.put("t", b"k", &original).unwrap();
    drop(writer);
    // Make COMMITSEQ unopenable so new handles have no published
    // head (the seq-less platform/FS case DB-7 calls out).
    let _ = std::fs::remove_file(dir.join("COMMITSEQ"));
    std::fs::create_dir(dir.join("COMMITSEQ")).unwrap();

    let hook_dyn: Arc<dyn IoHook> = hook.clone();
    let writer = Db::open(
        &dir,
        Options::default()
            .durability(Durability::Full)
            .auto_compact(false)
            .io_hook(hook_dyn),
    )
    .unwrap();
    let reader = Db::open(&dir, Options::default().auto_compact(false)).unwrap();
    assert_eq!(reader.get("t", b"k").unwrap(), Some(original.clone()));

    hook.armed_once.store(true, Ordering::SeqCst);

    let phantom = vec![b'P'; 600];
    let writer_thread = {
        let w = writer.clone();
        let phantom = phantom.clone();
        std::thread::spawn(move || w.put("t", b"k", &phantom))
    };
    let entered = gate.wait_entered();
    // Read while the writer is paused after write, before sync.
    let during = reader.get("t", b"k");
    gate.release();
    let write_result = writer_thread.join().unwrap();
    assert!(entered, "writer reached the sync gate");
    assert!(write_result.is_err(), "injected sync failure must fail");
    assert_ne!(
        during.unwrap(),
        Some(phantom.clone()),
        "reader applied an unsynced phantom frame"
    );
    // Rolled-back offset is reused for a different value.
    let replacement = vec![b'R'; 600];
    writer.put("t", b"k", &replacement).unwrap();
    let after = reader.get("t", b"k").unwrap();
    assert_ne!(
        after,
        Some(phantom),
        "reader served the rolled-back phantom value"
    );
    drop(writer);
    drop(reader);
    let reopened = Db::open(&dir, Options::default().auto_compact(false)).unwrap();
    assert_eq!(reopened.get("t", b"k").unwrap(), Some(replacement));
    cleanup(&dir);
}

/// IoHook that writes a partial frame head into the segment then
/// pauses (simulating a writer stopped mid-append) (DB-6).
struct PartialWriteHook {
    armed_once: AtomicBool,
    gate: Arc<Gate>,
    partial: Arc<Mutex<Vec<u8>>>,
    partial_offset: Arc<Mutex<u64>>,
}

impl IoHook for PartialWriteHook {
    fn on_write(&self, segment: &Path, offset: u64, data: &[u8]) -> Option<std::io::Result<()>> {
        if !self.armed_once.swap(false, Ordering::SeqCst) {
            return None;
        }
        let head = &data[..data.len().min(6)];
        let write_result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(segment)
                .map_err(std::io::Error::from)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(head)?;
            file.sync_all()?;
            Ok::<(), std::io::Error>(())
        })();
        *self.partial.lock().unwrap() = head.to_vec();
        *self.partial_offset.lock().unwrap() = offset;
        self.gate.enter_and_wait();
        match write_result {
            Ok(()) => Some(Err(std::io::Error::other("injected write failure"))),
            Err(e) => Some(Err(e)),
        }
    }
}

#[test]
fn seq_less_repair_reader_reload_never_truncates_live_segment() {
    // DB-6: a catch-up reload holds no file lock, so it must never
    // truncate the log or rewrite the MANIFEST — even on a handle
    // opened with repair=true. Here a repair reader reloads (peer
    // selective compaction changed the generation) while a writer
    // is paused mid-append in the active segment; the segment file
    // must be byte-for-byte untouched by the reload.
    let dir = temp_dir("reload-ntruncate");
    // Seed: 48 keys + churn, segment_bytes 2048 (closed churned
    // segment 0, more closed segments, one active).
    let seg0_len;
    {
        let db = Db::open(
            &dir,
            Options::default().segment_bytes(2048).auto_compact(false),
        )
        .unwrap();
        for i in 0..48u64 {
            db.put("t", format!("k{i:02}").as_bytes(), &vec![i as u8; 150])
                .unwrap();
        }
        for i in 0..6u64 {
            db.put("t", format!("k{i:02}").as_bytes(), &vec![0xEEu8; 150])
                .unwrap();
        }
        for i in 12..15u64 {
            db.put("t", format!("k{i:02}").as_bytes(), &vec![0xDDu8; 150])
                .unwrap();
        }
        drop(db);
        seg0_len = std::fs::metadata(dir.join("seg-000001-000001.log"))
            .unwrap()
            .len();
    }
    // Seq-less handles (no COMMITSEQ head to bound reload scans).
    let _ = std::fs::remove_file(dir.join("COMMITSEQ"));
    std::fs::create_dir(dir.join("COMMITSEQ")).unwrap();

    let gate = Arc::new(Gate::new());
    let partial: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let partial_offset: Arc<Mutex<u64>> = Arc::new(Mutex::new(0));
    let hook: Arc<PartialWriteHook> = Arc::new(PartialWriteHook {
        armed_once: AtomicBool::new(false),
        gate: gate.clone(),
        partial: partial.clone(),
        partial_offset: partial_offset.clone(),
    });
    let hook_dyn: Arc<dyn IoHook> = hook.clone();
    let writer = Db::open(
        &dir,
        Options::default()
            .segment_bytes(2048)
            .compact_soft_bytes(1024)
            .compact_max_bytes_per_run(seg0_len)
            .io_hook(hook_dyn),
    )
    .unwrap();
    let reader = Db::open(
        &dir,
        Options::default().segment_bytes(2048).repair(true),
    )
    .unwrap();
    assert_eq!(
        reader.get("t", b"k00").unwrap(),
        Some(vec![0xEEu8; 150])
    );
    // Peer selective compaction bumps the generation; the reader
    // has not caught up yet.
    writer.put("t", b"probe", b"trigger").unwrap();
    assert_eq!(writer.stats().unwrap().generation, 2, "selective ran");
    let manifest = primecortex_db::manifest::Manifest::load(&dir)
        .unwrap()
        .expect("manifest exists");
    let active_name = manifest.segments.last().expect("active segment").clone();
    let active_path = dir.join(&active_name);
    assert_eq!(
        std::fs::metadata(&active_path).unwrap().len(),
        2048,
        "active segment is preallocated at segment_bytes"
    );
    let logical_end = writer.stats().unwrap().active_segment_bytes;

    hook.armed_once.store(true, Ordering::SeqCst);
    let writer_thread = {
        let w = writer.clone();
        std::thread::spawn(move || w.put("t", b"partial", &vec![7u8; 50]))
    };
    let entered = gate.wait_entered();
    // Reader reloads now (generation changed), racing the paused
    // mid-append writer.
    let read_result = reader.get("t", b"k00");
    let len_after_reload = std::fs::metadata(&active_path).unwrap().len();
    let offset = *partial_offset.lock().unwrap();
    let bytes_after_reload = {
        use std::io::Read;
        let mut file = std::fs::File::open(&active_path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        let mut buf = vec![0u8; 6];
        // A truncating reload shrinks the file to `offset`, so a
        // short read here is itself the failure evidence; record
        // the count instead of panicking on read_exact.
        let count = file.read(&mut buf).unwrap_or(0);
        (count, buf)
    };
    let partial_bytes = partial.lock().unwrap().clone();
    gate.release();
    let write_result = writer_thread.join().unwrap();
    assert!(entered, "writer paused mid-append at the gate");
    assert!(write_result.is_err(), "injected write failure must fail");
    assert_eq!(offset, logical_end);
    assert_eq!(
        read_result.unwrap(),
        Some(vec![0xEEu8; 150]),
        "reader still serves pre-append values"
    );
    assert_eq!(
        len_after_reload, 2048,
        "reload truncated the live segment file"
    );
    assert_eq!(
        bytes_after_reload.1[..bytes_after_reload.0],
        partial_bytes[..],
        "reload mutated the in-flight frame bytes"
    );
    assert_eq!(bytes_after_reload.0, 6, "in-flight frame head truncated");
    // Writer rolled back and can commit cleanly afterwards.
    writer.put("t", b"after", b"ok").unwrap();
    drop(writer);
    drop(reader);
    let reopened = Db::open(
        &dir,
        Options::default().segment_bytes(2048).auto_compact(false),
    )
    .unwrap();
    assert_eq!(reopened.get("t", b"partial").unwrap(), None);
    assert_eq!(reopened.get("t", b"after").unwrap(), Some(b"ok".to_vec()));
    assert_eq!(
        reopened.get("t", b"k00").unwrap(),
        Some(vec![0xEEu8; 150])
    );
    cleanup(&dir);
}
