//! Debug-run smoke benchmark: single puts, point gets, prefix scans and
//! CRC-32C throughput. Prints ops/s lines; not a release benchmark.
//!
//! Run: `cargo run -p primecortex-db --example quickbench`

use std::time::Instant;

use primecortex_db::codec::crc::crc32c;
use primecortex_db::{Db, Durability, Key, Options};

fn main() {
    let dir = std::env::temp_dir().join(format!("pcx1-quickbench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db =
        Db::open(&dir, Options::default().durability(Durability::Normal)).expect("open bench db");

    // Single-put transactions.
    let puts = 2_000u64;
    let start = Instant::now();
    for i in 0..puts {
        db.put("bench", format!("k{i:08}").as_bytes(), &[b'v'; 200])
            .expect("put");
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "puts: {:.0} ops/s ({puts} single-tx puts)",
        puts as f64 / elapsed
    );

    // Point gets over the same keys.
    let gets = 20_000u64;
    let start = Instant::now();
    let mut sum = 0usize;
    for i in 0..gets {
        let key = format!("k{:08}", i % puts);
        sum += db
            .get("bench", key.as_bytes())
            .expect("get")
            .map(|v| v.len())
            .unwrap_or(0);
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "gets: {:.0} ops/s ({gets} durable-read gets, {sum} bytes)",
        gets as f64 / elapsed
    );

    // 1k-row prefix scans.
    db.write(|tx| {
        for i in 0..1_000u64 {
            tx.put(
                "sess",
                &Key::new().str("s1").u64(i).into_bytes(),
                &[b'm'; 200],
            )?;
        }
        Ok(())
    })
    .expect("seed scan rows");
    let prefix = Key::new().str("s1").into_bytes();
    let scans = 50u64;
    let start = Instant::now();
    let mut rows_total = 0usize;
    for _ in 0..scans {
        rows_total += db.scan_prefix("sess", &prefix).expect("scan").len();
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "scan_prefix(1k): {:.0} ops/s ({scans} scans, {} rows)",
        scans as f64 / elapsed,
        rows_total
    );

    // CRC-32C throughput (slicing-by-8).
    let mut buffer = vec![0u8; 16 * 1024 * 1024];
    for (i, byte) in buffer.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    let rounds = 7u64;
    let start = Instant::now();
    let mut acc = 0u32;
    for _ in 0..rounds {
        acc ^= crc32c(&buffer);
    }
    let elapsed = start.elapsed().as_secs_f64();
    let mib = (buffer.len() as f64 * rounds as f64) / (1024.0 * 1024.0);
    println!("crc32c: {:.0} MiB/s (checksum {acc:#010x})", mib / elapsed);

    println!("stats: {:?}", db.stats().expect("stats"));
    let _ = std::fs::remove_dir_all(&dir);
}
