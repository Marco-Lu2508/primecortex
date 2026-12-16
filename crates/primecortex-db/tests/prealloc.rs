// T1I: zero-ahead allocation windows (preallocation beyond the
// logical log end). The on-disk bytes there must stay zeroes under
// every outcome (commit, rotation, simulated power loss), because
// recovery reads them as the clean zero tail of the log.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Durability, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pcx5-db-prealloc-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts(segment_bytes: u64) -> Options {
    Options::default()
        .durability(Durability::Normal)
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

/// Logical end of a well-formed segment file: walk frame headers
/// (`magic | payload_len | crc | payload`) until the zero tail.
fn logical_end(path: &Path) -> u64 {
    let data = std::fs::read(path).unwrap();
    let mut pos = 0usize;
    while pos + 12 <= data.len() && &data[pos..pos + 4] == b"CDB1" {
        let payload_len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 12 + payload_len;
    }
    pos as u64
}

fn put_keys(db: &Db, n: u64, value_len: usize) {
    for i in 0..n {
        let key = format!("k{i:03}");
        let value = vec![(i % 251) as u8 + 1; value_len];
        db.put("t", key.as_bytes(), &value).unwrap();
    }
}

fn check_keys(db: &Db, n: u64, value_len: usize) {
    for i in 0..n {
        let key = format!("k{i:03}");
        let expected = vec![(i % 251) as u8 + 1; value_len];
        let got = db.get("t", key.as_bytes()).unwrap();
        assert_eq!(got.as_deref(), Some(expected.as_slice()), "key {key}");
    }
}

#[test]
fn fresh_segment_first_window_is_zero_written() {
    // The mechanism pin: creation must *write* the first window
    // (allocating blocks), not merely `set_len` a sparse file.
    // Against the pre-T1I sparse creation this test is red on
    // block allocation despite identical all-zero content.
    let dir = temp_dir("fresh-window");
    let db = Db::open(&dir, opts(64 * 1024 * 1024)).unwrap();
    db.put("t", b"k", b"v").unwrap();
    drop(db);
    let seg = &segment_files(&dir)[0];
    let meta = std::fs::metadata(seg).unwrap();
    assert_eq!(meta.len(), 64 * 1024 * 1024);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // T1J: the initial window is 256 KiB (geometric growth
        // to the 8 MiB cap happens only as the log grows).
        let window = 256 * 1024u64;
        assert!(
            meta.blocks() * 512 >= window * 9 / 10,
            "first window blocks allocated: {} bytes",
            meta.blocks() * 512
        );
        assert!(
            meta.blocks() * 512 <= window + 64 * 1024,
            "fresh segment over-allocated: {} bytes",
            meta.blocks() * 512
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zero_tail_and_rotation_reopen_cleanly() {
    // Small segments force rotations; closed segments carry a
    // zero-written region beyond their logical end. Reopen must
    // see exactly the committed values, and bytes past the last
    // frame of every segment must be zero (a nonzero tail in a
    // closed segment would reopen as corruption).
    let dir = temp_dir("rotation");
    {
        let db = Db::open(&dir, opts(8192)).unwrap();
        put_keys(&db, 60, 400);
    }
    let segs = segment_files(&dir);
    assert!(segs.len() >= 3, "rotations happened: {}", segs.len());
    for seg in &segs {
        let data = std::fs::read(seg).unwrap();
        let end = logical_end(seg) as usize;
        assert!(
            data[end..].iter().all(|b| *b == 0),
            "nonzero byte past logical end in {}",
            seg.display()
        );
    }
    let db = Db::open(&dir, opts(8192)).unwrap();
    check_keys(&db, 60, 400);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lost_zero_ahead_tail_reopens_after_power_loss_simulation() {
    // Simulate a crash that discards everything past each
    // segment's logical end (the unsynced allocation state):
    // truncate every segment file to its logical length and
    // reopen. Committed data must survive byte-for-byte and new
    // writes must land correctly in the re-sparsified tails.
    let dir = temp_dir("power-loss");
    {
        let db = Db::open(&dir, opts(8192)).unwrap();
        put_keys(&db, 60, 400);
    }
    for seg in segment_files(&dir) {
        let end = logical_end(&seg);
        let file = std::fs::OpenOptions::new().write(true).open(&seg).unwrap();
        file.set_len(end).unwrap();
    }
    let db = Db::open(&dir, opts(8192)).unwrap();
    check_keys(&db, 60, 400);
    // Appends after the simulated loss grow into the (now sparse)
    // tail again and stay readable across another reopen.
    put_keys(&db, 80, 400);
    drop(db);
    let db = Db::open(&dir, opts(8192)).unwrap();
    check_keys(&db, 80, 400);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ahead_window_crossing_keeps_zero_tail() {
    // Segments larger than the 8 MiB window: crossing the first
    // window exercises `ensure_zero_ahead` (the writer zero-writes
    // the next window ahead of the logical end). Bytes past every
    // segment's logical end must remain zero, and a reopen must
    // recover every value. Against a variant that fills the ahead
    // region with nonzero bytes this test is red twice over: the
    // raw tail assertion fails, and the closed segment's garbage
    // tail reopens as corruption.
    let dir = temp_dir("ahead-window");
    let segment_bytes = 16 * 1024 * 1024;
    {
        let db = Db::open(&dir, opts(segment_bytes)).unwrap();
        put_keys(&db, 900, 20_000);
    }
    let segs = segment_files(&dir);
    assert!(segs.len() >= 2, "rotation happened: {}", segs.len());
    for seg in &segs {
        let data = std::fs::read(seg).unwrap();
        let end = logical_end(seg) as usize;
        assert!(
            data[end..].iter().all(|b| *b == 0),
            "nonzero byte past logical end in {}",
            seg.display()
        );
    }
    let db = Db::open(&dir, opts(segment_bytes)).unwrap();
    check_keys(&db, 900, 20_000);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn alternating_handles_crossing_windows_reopen_cleanly() {
    // Two handles on one directory alternate commits across
    // zero-ahead window boundaries (1 MiB segments = 1 MiB
    // windows). Each handle's cached allocation mark lags the
    // peer's appends; generation-start alignment must keep
    // every value readable and tails zero after reopen.
    let dir = temp_dir("alternating");
    let segment_bytes = 1024 * 1024;
    let db_a = Db::open(&dir, opts(segment_bytes)).unwrap();
    let db_b = Db::open(&dir, opts(segment_bytes)).unwrap();
    let expected = |i: u64| vec![(i % 251) as u8 + 1; 200];
    for round in 0..26u64 {
        for (db, prefix) in [(&db_a, "a"), (&db_b, "b")] {
            let lo = round * 100;
            db.write(|tx| {
                for i in lo..lo + 100 {
                    let key = format!("{prefix}{i:05}");
                    tx.put("t", key.as_bytes(), &expected(i))?;
                }
                Ok(())
            })
            .unwrap();
        }
    }
    drop(db_a);
    drop(db_b);
    let segs = segment_files(&dir);
    assert!(segs.len() >= 2, "rotation happened: {}", segs.len());
    for seg in &segs {
        let data = std::fs::read(seg).unwrap();
        let end = logical_end(seg) as usize;
        assert!(
            data[end..].iter().all(|b| *b == 0),
            "nonzero byte past logical end in {}",
            seg.display()
        );
    }
    let db = Db::open(&dir, opts(segment_bytes)).unwrap();
    for prefix in ["a", "b"] {
        for i in 0..2600u64 {
            let key = format!("{prefix}{i:05}");
            assert_eq!(
                db.get("t", key.as_bytes()).unwrap().as_deref(),
                Some(expected(i).as_slice()),
                "key {key}"
            );
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
