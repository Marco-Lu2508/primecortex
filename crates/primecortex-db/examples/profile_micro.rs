//! Release profiling mode (T1E), syscall/CPU microbenchmarks:
//! flock pair, metadata, open/close, write, write+sync_data, frame
//! encode, CRC, and ascending map inserts. Companion to
//! `examples/profile.rs` (end-to-end A/B variants).
//!
//! Run: `cargo run --release -p primecortex-db --example profile_micro`

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::time::Instant;

use primecortex_db::codec::crc::crc32c;
use primecortex_db::codec::frame::{Op, encode_frame_into};
use primecortex_db::error::Error;

type ProfResult = Result<(), Error>;

fn report(name: &str, elapsed_ns: f64, ops: f64) {
    println!(
        "PROFILE {name:<28} {:>12.1} ns/op  {:>14.0} ops/s",
        elapsed_ns / ops,
        ops * 1e9 / elapsed_ns
    );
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

fn main() -> ProfResult {
    let dir = std::env::temp_dir().join(format!("pcx3-profile-micro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let n = 2_000u64;

    let lock_path = dir.join("LOCK");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    let start = Instant::now();
    for _ in 0..n {
        lock_file.lock()?;
        lock_file.unlock()?;
    }
    report(
        "flock_lock_unlock",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );

    let start = Instant::now();
    for _ in 0..n {
        std::hint::black_box(std::fs::metadata(&lock_path)?.len());
    }
    report(
        "metadata_small_file",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );

    let seg_path = dir.join("seg-000001-000001.log");
    std::fs::File::create(&seg_path)?;
    let start = Instant::now();
    for _ in 0..n {
        let file = std::fs::OpenOptions::new().append(true).open(&seg_path)?;
        drop(file);
    }
    report(
        "open_append_close",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );

    let frame = vec![7u8; 232];
    let write_path = dir.join("write-probe.log");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&write_path)?;
    let start = Instant::now();
    for _ in 0..n {
        file.write_all(&frame)?;
    }
    report("write_232b", start.elapsed().as_nanos() as f64, n as f64);
    file.sync_all()?;
    let sync_n = 300u64;
    let start = Instant::now();
    for _ in 0..sync_n {
        file.write_all(&frame)?;
        file.sync_data()?;
    }
    report(
        "write_232b_plus_sync_data",
        start.elapsed().as_nanos() as f64,
        sync_n as f64,
    );
    drop(file);
    let _ = std::fs::remove_file(&write_path);

    let ops = vec![Op::put(1, key(42), value(42, 200))];
    let mut out: Vec<u8> = Vec::with_capacity(512);
    let mut scratch: Vec<u8> = Vec::with_capacity(512);
    let enc_n = 20_000u64;
    let start = Instant::now();
    for _ in 0..enc_n {
        out.clear();
        std::hint::black_box(encode_frame_into(&mut out, &mut scratch, 7, &ops)?);
    }
    report(
        "encode_1op_200b",
        start.elapsed().as_nanos() as f64,
        enc_n as f64,
    );

    let payload = vec![3u8; 232];
    let start = Instant::now();
    for _ in 0..enc_n {
        std::hint::black_box(crc32c(&payload));
    }
    report("crc_232b", start.elapsed().as_nanos() as f64, enc_n as f64);

    let map_n = 200_000u64;
    let start = Instant::now();
    let mut tree: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for i in 0..map_n {
        tree.insert(key(i), value(i, 200));
    }
    report(
        "btree_insert_asc",
        start.elapsed().as_nanos() as f64,
        map_n as f64,
    );
    let start = Instant::now();
    let mut hash: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for i in 0..map_n {
        hash.insert(key(i), value(i, 200));
    }
    report(
        "hash_insert_asc",
        start.elapsed().as_nanos() as f64,
        map_n as f64,
    );
    std::hint::black_box((tree.len(), hash.len()));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
