// T29 lint policy: example binary; expect/unwrap is the failure diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T1F phase-split profiling for the rows T1E still lost: Full vs
//! Normal single-put (sync share), bulk 1M phases (closure overlay,
//! encode+CRC, snapshot cadence, write+apply derived), point gets
//! cold-frame vs warm passes, and scan phases (count vs materialize).
//! Companion to `profile.rs` (end-to-end) and `profile_micro.rs`
//! (syscall microbenchmarks); this file exists because `profile.rs`
//! is at the ~300-line module cap.
//!
//! Run: `cargo run --release -p primecortex-db --example profile_t1f`

use std::time::Instant;

use primecortex_db::codec::frame::{Op, encode_frame_into};
use primecortex_db::error::Error;
use primecortex_db::{Db, Durability, Key, Options};

type ProfResult = Result<(), Error>;

fn report(name: &str, elapsed_ns: f64, ops: f64) {
    println!(
        "PROFILE {name:<34} {:>12.1} ns/op  {:>14.0} ops/s",
        elapsed_ns / ops,
        ops * 1e9 / elapsed_ns
    );
}

fn derived(name: &str, total_ns_per_op: f64, known_ns_per_op: f64, ops: f64) {
    let rest = (total_ns_per_op - known_ns_per_op).max(0.0);
    println!(
        "PROFILE {name:<34} {:>12.1} ns/op  {:>14.0} ops/s (derived)",
        rest,
        ops * 1e9 / rest.max(1.0)
    );
}

fn load1() -> String {
    std::fs::read_to_string("/proc/loadavg").unwrap_or_default()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn key(i: u64) -> Vec<u8> {
    format!("k{i:08}").into_bytes()
}

fn value(i: u64, size: usize) -> Vec<u8> {
    let mut out = vec![(i % 251) as u8; size];
    if size >= 8 {
        out[..8].copy_from_slice(&i.to_le_bytes());
    }
    out
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pcx4-profile-t1f-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create profile dir");
    dir
}

fn elapsed_ns(start: Instant) -> f64 {
    start.elapsed().as_nanos() as f64
}

fn single_put(dir: &std::path::Path) -> ProfResult {
    let db = Db::open(dir, Options::default().durability(Durability::Normal))?;
    for i in 0..200u64 {
        db.put("kv", &key(i), &value(i, 200))?;
    }
    // Empty-tx cost: gate + file lock + catch-up check, no encode.
    let n = 20_000u64;
    let start = Instant::now();
    for _ in 0..n {
        db.write(|_| Ok(()))?;
    }
    report("empty_tx_lock_catchup", elapsed_ns(start), n as f64);
    let start = Instant::now();
    for i in 0..n {
        db.put("kv", &key(1_000 + i), &value(i, 200))?;
    }
    let normal_ns = elapsed_ns(start) / n as f64;
    report("single_put_normal_200b", normal_ns * n as f64, n as f64);
    drop(db);
    let db = Db::open(dir, Options::default().durability(Durability::Full))?;
    let full_n = 2_000u64;
    let start = Instant::now();
    for i in 0..full_n {
        db.put("kv", &key(100_000 + i), &value(i, 200))?;
    }
    let full_ns = elapsed_ns(start) / full_n as f64;
    report(
        "single_put_full_200b",
        full_ns * full_n as f64,
        full_n as f64,
    );
    derived(
        "full_minus_normal_sync_share",
        full_ns,
        normal_ns,
        full_n as f64,
    );
    drop(db);
    Ok(())
}

fn bulk_run(dir: &std::path::Path, n: u64, snapshot_every: u64, label: &str) -> Result<f64, Error> {
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(true)
            .snapshot_every_bytes(snapshot_every),
    )?;
    let start = Instant::now();
    db.write(|tx| {
        for i in 0..n {
            tx.put("kv", &key(i), &value(i, 200))?;
        }
        Ok(())
    })?;
    let total = elapsed_ns(start);
    report(label, total, n as f64);
    let stats = db.stats()?;
    println!(
        "PROFILE {label}_snapshots_taken {} segments {} last_snapshot_bytes {}",
        stats.snapshots_taken, stats.segments, stats.last_snapshot_bytes
    );
    drop(db);
    Ok(total / n as f64)
}

fn bulk(dir: &std::path::Path, n: u64) -> ProfResult {
    // Closure-only (aborted): overlay inserts + key/value clones.
    let db = Db::open(dir, Options::default().auto_compact(false))?;
    let start = Instant::now();
    let aborted = db.write(|tx| {
        for i in 0..n {
            tx.put("kv", &key(i), &value(i, 200))?;
        }
        Err::<(), Error>(Error::Codec("profile abort".into()))
    });
    assert!(aborted.is_err());
    let closure_ns = elapsed_ns(start) / n as f64;
    report("bulk_closure_only_aborted", closure_ns * n as f64, n as f64);
    drop(db);
    let total_ns = bulk_run(
        &dir.join("default-snap"),
        n,
        32 * 1024 * 1024,
        "bulk_one_tx_total_default",
    )?;
    bulk_run(
        &dir.join("no-snap"),
        n,
        0,
        "bulk_one_tx_total_no_periodic_snap",
    )?;
    // Encode+CRC only over a prebuilt op list of the same shape.
    let ops: Vec<Op> = (0..n).map(|i| Op::put(1, key(i), value(i, 200))).collect();
    let mut out: Vec<u8> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let start = Instant::now();
    let locs = encode_frame_into(&mut out, &mut scratch, 1, &ops)?;
    std::hint::black_box(locs.len());
    let enc_ns = elapsed_ns(start) / n as f64;
    report("bulk_encode_crc_only", enc_ns * n as f64, n as f64);
    derived(
        "bulk_write_apply_writes_derived",
        total_ns,
        closure_ns + enc_ns,
        n as f64,
    );
    Ok(())
}

fn gets(dir: &std::path::Path, size: usize, seeded: u64, queries: u64) -> ProfResult {
    {
        let db = Db::open(
            dir,
            Options::default()
                .durability(Durability::Normal)
                .auto_compact(false),
        )?;
        let mut done = 0u64;
        while done < seeded {
            let end = (done + 5_000).min(seeded);
            let from = done;
            db.write(|tx| {
                for i in from..end {
                    tx.put("kv", &key(i), &value(i, size))?;
                }
                Ok(())
            })?;
            done = end;
        }
        drop(db);
    }
    let mut rng = Rng(0xC0FFEE);
    let stream: Vec<u64> = (0..queries).map(|_| rng.next() % seeded).collect();
    // Reopen: snapshot/replay state as the bench harness sees it.
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false),
    )?;
    for &idx in stream.iter().take(200) {
        std::hint::black_box(db.get("kv", &key(idx))?);
    }
    for pass in ["pass1", "pass2"] {
        let start = Instant::now();
        let mut bytes = 0usize;
        for &idx in &stream {
            bytes += db.get("kv", &key(idx))?.map_or(0, |v| v.len());
        }
        std::hint::black_box(bytes);
        report(
            &format!("point_get_{size}b_{pass}"),
            elapsed_ns(start),
            queries as f64,
        );
    }
    drop(db);
    Ok(())
}

fn scans(dir: &std::path::Path) -> ProfResult {
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false),
    )?;
    db.write(|tx| {
        for s in 0..100u64 {
            let session = format!("s{s:03}");
            for seq in 0..1_000u64 {
                let k = Key::new().str(&session).u64(seq).into_bytes();
                tx.put("kv", &k, &value(s * 1_000 + seq, 200))?;
            }
        }
        Ok(())
    })?;
    drop(db);
    // Reopen so refs match the bench harness (snapshot/replay state).
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false),
    )?;
    let prefix = Key::new().str("s001").into_bytes();
    for _ in 0..5 {
        std::hint::black_box(db.scan_prefix("kv", &prefix)?.len());
    }
    let n = 200u64;
    let start = Instant::now();
    let mut rows = 0usize;
    for _ in 0..n {
        rows += db.scan_prefix("kv", &prefix)?.len();
    }
    std::hint::black_box(rows);
    let scan_ns = elapsed_ns(start) / n as f64;
    report("scan_prefix_1k_200b", scan_ns * n as f64, n as f64);
    // Count-only: key iteration without value materialization/alloc.
    let cn = 2_000u64;
    let start = Instant::now();
    let mut cnt = 0usize;
    for _ in 0..cn {
        cnt += db.read(|r| Ok(r.count_prefix("kv", &prefix)))?;
    }
    std::hint::black_box(cnt);
    let count_ns = elapsed_ns(start) / cn as f64;
    report("scan_count_prefix_1k", count_ns * cn as f64, cn as f64);
    derived("scan_materialize_1k_derived", scan_ns, count_ns, n as f64);
    drop(db);
    Ok(())
}

fn main() -> ProfResult {
    let bulk_n: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(200_000);
    println!("PROFILE load1_before {}", load1().trim());
    let base = fresh_dir("all");
    single_put(&base.join("single"))?;
    bulk(&base.join("bulk"), bulk_n)?;
    gets(&base.join("gets-200"), 200, 200_000, 50_000)?;
    gets(&base.join("gets-2k"), 2048, 50_000, 20_000)?;
    scans(&base.join("scans"))?;
    println!("PROFILE load1_after {}", load1().trim());
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
