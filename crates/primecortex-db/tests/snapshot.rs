// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Snapshots and hints: snapshot-open equals full-replay state,
//! corrupt/unknown snapshots fall back with a stats flag, hint
//! opens equal scan opens, lazy value CRC, maintainer
//! snapshot/restore hooks, and the periodic snapshot cadence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use primecortex_db::{Db, Error, Maintainer, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx2-snap-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
    }
}

fn files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let path = e.ok()?.path();
            path.to_string_lossy().ends_with(suffix).then_some(path)
        })
        .collect();
    out.sort();
    out
}

fn seed(db: &Db, n: u64) {
    for i in 0..n {
        db.put("t", format!("k{i:04}").as_bytes(), &[(i % 251) as u8; 160])
            .unwrap();
    }
    for i in (0..n).filter(|i| i % 7 == 0) {
        db.put("t", format!("k{i:04}").as_bytes(), b"updated")
            .unwrap();
    }
    for i in (0..n).filter(|i| i % 11 == 0) {
        db.delete("t", format!("k{i:04}").as_bytes()).unwrap();
    }
}

fn scan_all(db: &Db) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.scan_prefix("t", b"").unwrap()
}

#[test]
fn snapshot_open_equals_full_replay_state() {
    let dir = temp_dir("eq");
    let opts = || Options::default().segment_bytes(2048).auto_compact(false);
    let db = Db::open(&dir, opts()).unwrap();
    seed(&db, 300);
    db.snapshot().unwrap();
    let stats = db.stats().unwrap();
    assert!(
        stats.last_snapshot_bytes > 0,
        "snapshot recorded: {stats:?}"
    );
    assert!(stats.snapshots_taken >= 1);
    // Tail writes after the snapshot replay on top of it at open.
    for i in 0..40u64 {
        db.put("t", format!("tail{i:03}").as_bytes(), b"tail-value")
            .unwrap();
    }
    db.delete("t", b"k0001").unwrap();
    let expected = scan_all(&db);
    drop(db);

    // Snapshot + tail open.
    let db = Db::open(&dir, opts()).unwrap();
    assert!(!db.stats().unwrap().snapshot_ignored);
    assert_eq!(scan_all(&db), expected);
    drop(db);

    // Full replay: same directory minus the snapshot file (the
    // manifest still names it, so the loader must ignore + replay).
    let replay_dir = temp_dir("eq-replay");
    copy_dir(&dir, &replay_dir);
    for snap in files_with_suffix(&replay_dir, ".idx") {
        std::fs::remove_file(snap).unwrap();
    }
    let db = Db::open(&replay_dir, opts()).unwrap();
    assert!(db.stats().unwrap().snapshot_ignored);
    assert_eq!(scan_all(&db), expected);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&replay_dir);
}

#[test]
fn corrupt_and_unknown_version_snapshot_fall_back_with_flag() {
    for mode in ["corrupt", "version"] {
        let dir = temp_dir(mode);
        let db = Db::open(&dir, Options::default().auto_compact(false)).unwrap();
        seed(&db, 120);
        db.snapshot().unwrap();
        db.put("t", b"tail", b"after-snapshot").unwrap();
        let expected = scan_all(&db);
        drop(db);

        let snaps = files_with_suffix(&dir, ".idx");
        assert_eq!(snaps.len(), 1, "one snapshot file");
        let mut bytes = std::fs::read(&snaps[0]).unwrap();
        if mode == "corrupt" {
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0xFF;
        } else {
            bytes[4..8].copy_from_slice(&999u32.to_le_bytes());
        }
        std::fs::write(&snaps[0], &bytes).unwrap();

        let db = Db::open(&dir, Options::default().auto_compact(false)).unwrap();
        let stats = db.stats().unwrap();
        assert!(stats.snapshot_ignored, "{mode} snapshot flagged: {stats:?}");
        assert_eq!(scan_all(&db), expected, "{mode} full replay state");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn hint_open_equals_scan_open_and_corrupt_hint_falls_back() {
    let dir = temp_dir("hint");
    let opts = || Options::default().segment_bytes(1024).auto_compact(false);
    let db = Db::open(&dir, opts()).unwrap();
    seed(&db, 200);
    let expected = scan_all(&db);
    drop(db);
    let hints = files_with_suffix(&dir, ".hint");
    assert!(!hints.is_empty(), "rotation wrote hint files");

    // As-is (hint) open.
    let db = Db::open(&dir, opts()).unwrap();
    assert_eq!(scan_all(&db), expected);
    drop(db);

    // No-hint (scan) open on a copy.
    let scan_dir = temp_dir("hint-scan");
    copy_dir(&dir, &scan_dir);
    for hint in files_with_suffix(&scan_dir, ".hint") {
        std::fs::remove_file(hint).unwrap();
    }
    let db = Db::open(&scan_dir, opts()).unwrap();
    assert_eq!(scan_all(&db), expected);
    drop(db);

    // Corrupt-hint open falls back to scanning that segment.
    let corrupt_dir = temp_dir("hint-corrupt");
    copy_dir(&dir, &corrupt_dir);
    let hint_path = files_with_suffix(&corrupt_dir, ".hint").remove(0);
    let mut bytes = std::fs::read(&hint_path).unwrap();
    bytes[12] ^= 0xFF;
    std::fs::write(&hint_path, &bytes).unwrap();
    let db = Db::open(&corrupt_dir, opts()).unwrap();
    assert_eq!(scan_all(&db), expected);
    drop(db);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&scan_dir);
    let _ = std::fs::remove_dir_all(&corrupt_dir);
}

#[test]
fn lazy_value_crc_catches_corruption_after_snapshot_open() {
    let dir = temp_dir("lazy");
    let mut opts = Options::default().auto_compact(false);
    opts.cache_bytes = 0;
    let big = vec![0xABu8; 2000];
    let db = Db::open(&dir, opts.clone()).unwrap();
    db.put("t", b"small", b"fine").unwrap();
    db.put("t", b"big", &big).unwrap();
    db.snapshot().unwrap();
    drop(db);

    // Flip one byte inside the big value on disk. The snapshot covers
    // this frame, so open does not scan it; the first read must fail.
    let seg = files_with_suffix(&dir, ".log").remove(0);
    let mut bytes = std::fs::read(&seg).unwrap();
    let pos = bytes
        .windows(big.len())
        .position(|w| w == big.as_slice())
        .expect("big value found in segment");
    bytes[pos + 100] ^= 0xFF;
    std::fs::write(&seg, &bytes).unwrap();

    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.get("t", b"small").unwrap(), Some(b"fine".to_vec()));
    let err = db.get("t", b"big").unwrap_err();
    assert!(
        matches!(err, Error::Corruption { .. }),
        "lazy CRC mismatch is Corruption, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Test maintainer with a tiny own snapshot format (entry count +
/// length-prefixed pairs), counting hook invocations.
#[derive(Default)]
struct CountingMaintainer {
    data: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    rebuild_calls: AtomicU64,
    restore_calls: AtomicU64,
    snapshot_calls: AtomicU64,
}

fn encode_map(map: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut out = (map.len() as u32).to_le_bytes().to_vec();
    for (key, value) in map {
        out.extend_from_slice(&(key.len() as u32).to_le_bytes());
        out.extend_from_slice(key);
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value);
    }
    out
}

fn decode_map(bytes: &[u8]) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut pos = 0usize;
    let take_u32 = |pos: &mut usize| -> Option<u32> {
        let slice = bytes.get(*pos..*pos + 4)?;
        *pos += 4;
        Some(u32::from_le_bytes(slice.try_into().ok()?))
    };
    let count = take_u32(&mut pos)?;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let klen = take_u32(&mut pos)? as usize;
        let key = bytes.get(pos..pos + klen)?.to_vec();
        pos += klen;
        let vlen = take_u32(&mut pos)? as usize;
        let value = bytes.get(pos..pos + vlen)?.to_vec();
        pos += vlen;
        map.insert(key, value);
    }
    (pos == bytes.len()).then_some(map)
}

impl Maintainer for CountingMaintainer {
    fn on_put(&self, _table: &str, key: &[u8], _old: Option<&[u8]>, new: &[u8]) {
        self.data.lock().unwrap().insert(key.to_vec(), new.to_vec());
    }

    fn on_delete(&self, _table: &str, key: &[u8], _old: &[u8]) {
        self.data.lock().unwrap().remove(key);
    }

    fn rebuild(&self, _table: &str, iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + Send>) {
        self.rebuild_calls.fetch_add(1, Ordering::SeqCst);
        *self.data.lock().unwrap() = iter.collect();
    }

    fn snapshot(&self, _table: &str) -> Option<Vec<u8>> {
        self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
        Some(encode_map(&self.data.lock().unwrap()))
    }

    fn restore(&self, _table: &str, bytes: &[u8]) -> bool {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        match decode_map(bytes) {
            Some(map) => {
                *self.data.lock().unwrap() = map;
                true
            }
            None => false,
        }
    }
}

#[test]
fn maintainer_snapshot_hooks_restore_plus_tail() {
    let dir = temp_dir("maint");
    let opts = || Options::default().auto_compact(false);
    let db = Db::open(&dir, opts()).unwrap();
    let maintainer = Arc::new(CountingMaintainer::default());
    db.add_maintainer("t", maintainer.clone()).unwrap();
    for i in 1..=5u64 {
        db.put("t", format!("k{i}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.snapshot().unwrap();
    assert!(maintainer.snapshot_calls.load(Ordering::SeqCst) >= 1);
    // Tail writes after the snapshot must reach a restored maintainer.
    db.put("t", b"k6", b"v6").unwrap();
    db.delete("t", b"k1").unwrap();
    drop(db);

    let db = Db::open(&dir, opts()).unwrap();
    let restored = Arc::new(CountingMaintainer::default());
    db.add_maintainer("t", restored.clone()).unwrap();
    assert_eq!(restored.restore_calls.load(Ordering::SeqCst), 1);
    assert_eq!(restored.rebuild_calls.load(Ordering::SeqCst), 0);
    let expected: BTreeMap<Vec<u8>, Vec<u8>> = (2..=6u64)
        .map(|i| (format!("k{i}").into_bytes(), format!("v{i}").into_bytes()))
        .collect();
    assert_eq!(*restored.data.lock().unwrap(), expected);
    db.put("t", b"k7", b"v7").unwrap();
    assert_eq!(
        restored.data.lock().unwrap().get(b"k7".as_slice()),
        Some(&b"v7".to_vec())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn periodic_snapshot_taken_by_appended_bytes() {
    let dir = temp_dir("periodic");
    let opts = Options::default()
        .segment_bytes(1 << 20)
        .snapshot_every_bytes(1024);
    let db = Db::open(&dir, opts).unwrap();
    let mut taken = false;
    for i in 0..200u64 {
        db.put("t", format!("k{i:04}").as_bytes(), &[b'x'; 200])
            .unwrap();
        if db.stats().unwrap().snapshots_taken >= 1 {
            taken = true;
            break;
        }
    }
    assert!(taken, "periodic snapshot written without explicit call");
    assert!(db.stats().unwrap().last_snapshot_bytes > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn periodic_snapshot_cadence_scales_with_last_snapshot_size() {
    // T1F item 2a: due at max(snapshot_every_bytes, 4x last size).
    let dir = temp_dir("cadence");
    let seed_opts = Options::default()
        .segment_bytes(1 << 20)
        .snapshot_every_bytes(0);
    {
        let db = Db::open(&dir, seed_opts).unwrap();
        db.write(|tx| {
            for i in 0..5_000u64 {
                tx.put("t", format!("k{i:06}").as_bytes(), &[b'x'; 200])?;
            }
            Ok(())
        })
        .unwrap();
        db.snapshot().unwrap();
    }
    let opts = Options::default()
        .segment_bytes(1 << 20)
        .snapshot_every_bytes(1024);
    let db = Db::open(&dir, opts).unwrap();
    let last_size = db.stats().unwrap().last_snapshot_bytes;
    assert!(last_size > 10_000, "seed snapshot size {last_size}");
    let due_at = last_size.saturating_mul(4);
    let mut i = 5_000u64;
    loop {
        let stats = db.stats().unwrap();
        if stats.snapshots_taken > 0 {
            break;
        }
        // A 100-put chunk appends ~23 KiB; only assert "not due
        // yet" when a whole chunk cannot cross the window (the
        // crossing chunk legitimately triggers the snapshot,
        // which resets the counter).
        if stats.bytes_since_snapshot + 30_000 < due_at {
            assert_eq!(
                stats.snapshots_taken, 0,
                "snapshot taken early at {} of {} due bytes",
                stats.bytes_since_snapshot, due_at
            );
        }
        db.write(|tx| {
            for j in i..i + 100 {
                tx.put("t", format!("k{j:06}").as_bytes(), &[b'y'; 200])?;
            }
            Ok(())
        })
        .unwrap();
        i += 100;
        assert!(i < 20_000, "cadence window never reached");
    }
    // Past the 4x window the next periodic snapshot fires.
    let mut taken = false;
    for j in i..i + 2_000 {
        db.put("t", format!("k{j:06}").as_bytes(), &[b'z'; 200])
            .unwrap();
        if db.stats().unwrap().snapshots_taken >= 1 {
            taken = true;
            break;
        }
    }
    assert!(taken, "no snapshot after the 4x cadence window");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T1G: a periodic snapshot that becomes due inside a commit is
/// armed by that commit and taken after the NEXT commit, never
/// inside the triggering write (bulk-window cost). Data and
/// reopen stay intact either way.
#[test]
fn periodic_snapshot_defers_to_next_commit() {
    let dir = temp_dir("defer");
    let opts = Options::default()
        .segment_bytes(1 << 20)
        .snapshot_every_bytes(1024);
    let db = Db::open(&dir, opts).unwrap();
    // One chunk appends ~23 KiB, far past the 1024-byte cadence on
    // a fresh db: due fires inside this write's maintenance.
    db.write(|tx| {
        for i in 0..100u64 {
            tx.put("t", format!("k{i:06}").as_bytes(), &[b'x'; 200])?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        db.stats().unwrap().snapshots_taken,
        0,
        "triggering commit must not pay the snapshot"
    );
    // The next commit's maintenance takes the armed snapshot.
    db.put("t", b"k000100", &[b'y'; 200]).unwrap();
    assert_eq!(
        db.stats().unwrap().snapshots_taken,
        1,
        "armed snapshot lands after the next commit"
    );
    assert_eq!(
        db.get("t", b"k000042").unwrap(),
        Some(vec![b'x'; 200]),
        "values intact across the deferred snapshot"
    );
    drop(db);
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(db.get("t", b"k000100").unwrap(), Some(vec![b'y'; 200]));
    let _ = std::fs::remove_dir_all(&dir);
}
