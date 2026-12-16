// T1J: adaptive zero-ahead windows. A fresh store keeps a
// small initial window (256 KiB by default) instead of the
// fixed 8 MiB T1I window; the writer doubles the extension
// step up to the 8 MiB cap as the log grows. Crash variants
// discard or partially retain the zero-ahead region at every
// extension step: no torn frame may be accepted and recovery
// must stay consistent. Against an ordering-broken variant
// (frame written, then the zero step overwriting its tail)
// the value checks here fail on the crossed frames.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);
const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const VALUE_LEN: usize = 20_000;

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pcx5-db-adaptive-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts(segment_bytes: u64) -> Options {
    Options::default()
        .segment_bytes(segment_bytes)
        .auto_compact(false)
        .snapshot_every_bytes(0)
}

fn segment_files(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("seg-") && name.ends_with(".log")).then_some(e.path())
        })
        .collect();
    names.sort();
    names
}

fn logical_end(path: &Path) -> u64 {
    let data = std::fs::read(path).unwrap();
    let mut pos = 0usize;
    while pos + 12 <= data.len() && &data[pos..pos + 4] == b"CDB1" {
        let payload_len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 12 + payload_len;
    }
    pos as u64
}

#[cfg(unix)]
fn real_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().blocks() * 512
}

fn value(i: u64, len: usize) -> Vec<u8> {
    vec![(i % 251) as u8 + 1; len]
}

fn put_n(db: &Db, from: u64, to: u64) {
    for i in from..to {
        db.put("t", format!("k{i:06}").as_bytes(), &value(i, VALUE_LEN))
            .unwrap();
    }
}

fn check_n(db: &Db, to: u64) {
    for i in 0..to {
        let got = db.get("t", format!("k{i:06}").as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(value(i, VALUE_LEN).as_slice()),
            "key k{i:06}"
        );
    }
}

fn check_zero_tails(dir: &Path) {
    for seg in segment_files(dir) {
        let data = std::fs::read(&seg).unwrap();
        let end = logical_end(&seg) as usize;
        assert!(
            data[end..].iter().all(|b| *b == 0),
            "nonzero byte past logical end in {}",
            seg.display()
        );
    }
}

fn next_mark(end: u64) -> u64 {
    let mut mark = 256 * KIB;
    while mark <= end {
        mark += mark.min(8 * MIB);
    }
    mark
}

#[test]
fn fresh_store_real_disk_within_512kib() {
    // Red at a998bde: the fixed 8 MiB creation window makes
    // this ~8 MiB. Apparent size stays the 64 MiB preallocation.
    let dir = temp_dir("fresh");
    {
        let db = Db::open(&dir, opts(64 * MIB)).unwrap();
        db.put("t", b"k", b"v").unwrap();
    }
    #[cfg(unix)]
    {
        let mut total = 0u64;
        for entry in std::fs::read_dir(&dir).unwrap() {
            total += real_bytes(&entry.unwrap().path());
        }
        assert!(
            total <= 512 * KIB,
            "fresh store real disk {total} bytes exceeds 512 KiB"
        );
    }
    let segs = segment_files(&dir);
    assert_eq!(segs.len(), 1);
    assert_eq!(std::fs::metadata(&segs[0]).unwrap().len(), 64 * MIB);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_initial_window_shrinks_fresh_footprint() {
    let dir = temp_dir("custom-initial");
    let options = opts(64 * MIB)
        .prealloc_initial_bytes(64 * KIB)
        .prealloc_max_bytes(128 * KIB);
    {
        let db = Db::open(&dir, options).unwrap();
        db.put("t", b"k", b"v").unwrap();
    }
    #[cfg(unix)]
    {
        let real = real_bytes(&segment_files(&dir)[0]);
        assert!(
            real <= 128 * KIB,
            "custom initial window allocated {real} bytes, want <= 128 KiB"
        );
    }
    let db = Db::open(&dir, opts(64 * MIB)).unwrap();
    assert_eq!(db.get("t", b"k").unwrap().as_deref(), Some(b"v".as_slice()));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fifty_mb_reaches_cap_with_bounded_zero_ahead() {
    // ~52 MiB of 20 KB single puts in one 64 MiB segment. The
    // step reaches the 8 MiB cap (unit-pinned in `prealloc`),
    // so real disk past the logical end stays within one cap
    // step plus slack, tails stay zero, values stay intact.
    let dir = temp_dir("fifty-mb");
    let n = 2700u64;
    {
        let db = Db::open(&dir, opts(64 * MIB)).unwrap();
        put_n(&db, 0, n);
    }
    let seg = &segment_files(&dir)[0];
    let logical = logical_end(seg);
    assert!(logical > 50 * MIB, "logical {logical} bytes");
    #[cfg(unix)]
    {
        let real = real_bytes(seg);
        assert!(real >= logical, "real {real} < logical {logical}");
        assert!(
            real <= logical + 8 * MIB + 64 * KIB,
            "real {real} exceeds logical {logical} by more than the 8 MiB cap"
        );
    }
    check_zero_tails(&dir);
    let db = Db::open(&dir, opts(64 * MIB)).unwrap();
    check_n(&db, n);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn truncate_seg(dir: &Path, len: u64) {
    let seg = &segment_files(dir)[0];
    std::fs::OpenOptions::new()
        .write(true)
        .open(seg)
        .unwrap()
        .set_len(len)
        .unwrap();
}

#[test]
fn crash_at_every_extension_step_reopens_consistent() {
    // At each geometric boundary: (A) discard the zero-ahead
    // region (truncate to the logical end), then (B) retain
    // only half the step (killed mid zero-write). Both reopen
    // with every committed value intact and accept appends. A
    // final torn frame at the last boundary is dropped.
    let dir = temp_dir("crash-steps");
    let boundaries = [
        256 * KIB,
        512 * KIB,
        MIB,
        2 * MIB,
        4 * MIB,
        8 * MIB,
        16 * MIB,
    ];
    let mut written = 0u64;
    let mut db = Db::open(&dir, opts(64 * MIB)).unwrap();
    for &boundary in &boundaries {
        let target = (boundary / 20_000) + 2;
        if target > written {
            put_n(&db, written, target);
            written = target;
        }
        let seg = segment_files(&dir)[0].clone();
        let logical = logical_end(&seg);
        assert!(logical > boundary, "logical {logical} past {boundary}");
        drop(db);
        truncate_seg(&dir, logical);
        db = Db::open(&dir, opts(64 * MIB)).unwrap();
        check_n(&db, written);
        drop(db);
        let mid = logical + (next_mark(logical) - logical) / 2;
        truncate_seg(&dir, mid);
        db = Db::open(&dir, opts(64 * MIB)).unwrap();
        check_n(&db, written);
        put_n(&db, written, written + 1);
        written += 1;
        check_n(&db, written);
    }
    drop(db);
    let logical = logical_end(&segment_files(&dir)[0]);
    truncate_seg(&dir, logical - 1);
    let db = Db::open(&dir, opts(64 * MIB)).unwrap();
    check_n(&db, written - 1);
    assert_eq!(
        db.get("t", format!("k{:06}", written - 1).as_bytes())
            .unwrap(),
        None,
        "torn last frame must not be accepted"
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn alternating_handles_cross_custom_window_boundaries() {
    // T1I contention shape on adaptive windows: two handles
    // alternate commits across many small steps (64 KiB
    // initial doubling to a 256 KiB cap). Peer alignment must
    // keep every value intact and tails zero.
    let dir = temp_dir("alternating");
    let options = || {
        opts(4 * MIB)
            .prealloc_initial_bytes(64 * KIB)
            .prealloc_max_bytes(256 * KIB)
    };
    let db_a = Db::open(&dir, options()).unwrap();
    let db_b = Db::open(&dir, options()).unwrap();
    let rounds = 160u64;
    for i in 0..rounds {
        for (db, prefix) in [(&db_a, "a"), (&db_b, "b")] {
            let key = format!("{prefix}{i:05}");
            db.put("t", key.as_bytes(), &value(i, 8192)).unwrap();
        }
    }
    drop(db_a);
    drop(db_b);
    check_zero_tails(&dir);
    let db = Db::open(&dir, options()).unwrap();
    for prefix in ["a", "b"] {
        for i in 0..rounds {
            let key = format!("{prefix}{i:05}");
            assert_eq!(
                db.get("t", key.as_bytes()).unwrap().as_deref(),
                Some(value(i, 8192).as_slice()),
                "key {key}"
            );
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
