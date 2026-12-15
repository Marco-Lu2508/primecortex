//! Recovery: torn tails at every offset, mid-log corruption, repair
//! mode, and IoHook-driven faults (failed sync/write/rename).

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use primecortex_db::{Db, Durability, Error, IoHook, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pcx1-db-recovery-{tag}-{}-{n}",
        std::process::id()
    ));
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
            before_last = std::fs::metadata(segment_path(dir)).unwrap().len();
        }
        db.put("t", format!("k{i}").as_bytes(), format!("value-{i}").as_bytes())
            .unwrap();
    }
    let after = std::fs::metadata(segment_path(dir)).unwrap().len();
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
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&seg)
            .unwrap();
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
    let frame2_start = std::fs::metadata(segment_path(&dir)).unwrap().len();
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
    let frame2_start = std::fs::metadata(segment_path(&dir)).unwrap().len();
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
    build_fixture(&dir, 3);
    let seg = segment_path(&dir);
    let valid_len = std::fs::metadata(&seg).unwrap().len();
    {
        let mut file = std::fs::OpenOptions::new().append(true).open(&seg).unwrap();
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
    fn on_write(
        &self,
        segment: &Path,
        offset: u64,
        data: &[u8],
    ) -> Option<std::io::Result<()>> {
        if self.fail_write_partial.load(Ordering::SeqCst) {
            // Simulate a torn write: half the frame lands, then failure.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(segment)
                .ok()?;
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.write_all(&data[..data.len() / 2]).ok()?;
            return Some(Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected partial write",
            )));
        }
        None
    }

    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected sync failure",
            ));
        }
        Ok(())
    }

    fn on_rename(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        if self.fail_rename.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected rename failure",
            ));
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
        db.put("t", format!("k{i}").as_bytes(), b"v1234567890").unwrap();
    }
    faults.fail_rename.store(true, Ordering::SeqCst);
    // This put needs rotation (segment is near/full past 512 bytes) and
    // the manifest store during rotation fails -> put fails cleanly.
    let mut failed = false;
    for i in 100..140u64 {
        if db.put("t", format!("k{i}").as_bytes(), b"v1234567890").is_err() {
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

