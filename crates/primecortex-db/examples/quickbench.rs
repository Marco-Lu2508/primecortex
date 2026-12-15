//! Debug-run smoke benchmark: single puts, point gets, prefix scans and
//! CRC-32C throughput. Prints ops/s lines; not a release benchmark.
//!
//! Run: `cargo run -p primecortex-db --example quickbench`

use std::time::Instant;

use primecortex_db::codec::crc::crc32c;
use primecortex_db::fts::FtsMode;
use primecortex_db::{Db, Durability, FtsDef, Key, Options, TableDef, VectorDef};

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

    // Open time with 100k keys: snapshot vs full replay (debug smoke).
    let open_dir =
        std::env::temp_dir().join(format!("pcx2-quickbench-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&open_dir);
    let keys = 100_000u64;
    {
        let db = Db::open(&open_dir, Options::default().auto_compact(false)).expect("open 100k db");
        let mut done = 0u64;
        while done < keys {
            let end = (done + 5_000).min(keys);
            let from = done;
            db.write(|tx| {
                for i in from..end {
                    tx.put("bench", format!("k{i:08}").as_bytes(), &[b'v'; 200])?;
                }
                Ok(())
            })
            .expect("seed 100k");
            done = end;
        }
        db.snapshot().expect("snapshot 100k");
    }
    let snapshot_open = {
        let start = Instant::now();
        let db =
            Db::open(&open_dir, Options::default().auto_compact(false)).expect("snapshot open");
        let elapsed = start.elapsed();
        assert_eq!(db.stats().expect("stats").keys, keys as usize + 1);
        elapsed
    };
    for entry in std::fs::read_dir(&open_dir).expect("read open dir") {
        let path = entry.expect("entry").path();
        if path.to_string_lossy().ends_with(".idx") {
            std::fs::remove_file(&path).expect("remove snapshot");
        }
    }
    let replay_open = {
        let start = Instant::now();
        let db = Db::open(&open_dir, Options::default().auto_compact(false)).expect("replay open");
        let elapsed = start.elapsed();
        assert_eq!(db.stats().expect("stats").keys, keys as usize + 1);
        elapsed
    };
    println!(
        "open_snapshot(100k): {:.1} ms",
        snapshot_open.as_secs_f64() * 1000.0
    );
    println!(
        "open_replay(100k): {:.1} ms",
        replay_open.as_secs_f64() * 1000.0
    );
    let _ = std::fs::remove_dir_all(&open_dir);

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

    // Full-text top-10 over 20k documents (debug smoke number).
    db.define(
        TableDef::new("bench_fts").with_fts(FtsDef::new(|value: &[u8]| {
            String::from_utf8_lossy(value).into_owned()
        })),
    )
    .expect("define fts");
    let fts_docs = 20_000u64;
    let start = Instant::now();
    db.write(|tx| {
        for i in 0..fts_docs {
            tx.put(
                "bench_fts",
                format!("doc{i:06}").as_bytes(),
                format!("alpha beta gamma common words document number {i} quick brown fox")
                    .as_bytes(),
            )?;
        }
        Ok(())
    })
    .expect("seed fts docs");
    println!(
        "fts_seed_20k: {:.2}s ({fts_docs} docs in one tx)",
        start.elapsed().as_secs_f64()
    );
    let fts_queries = 50u64;
    let start = Instant::now();
    let mut fts_hits = 0usize;
    for _ in 0..fts_queries {
        fts_hits += db
            .search_text("bench_fts", "alpha quick fox", FtsMode::Or, None, 10)
            .expect("fts search")
            .len();
    }
    println!(
        "fts_top10_20k: {:.3} ms/query ({fts_queries} queries, {fts_hits} hits)",
        start.elapsed().as_secs_f64() * 1000.0 / fts_queries as f64
    );

    // Vector top-10 over 20k x 384 (values are raw LE f32 chunks).
    db.define(
        TableDef::new("bench_vec").with_vector(VectorDef::new(384, |value: &[u8]| {
            Some(
                value
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|chunk| f32::from_le_bytes(*chunk))
                    .collect(),
            )
        })),
    )
    .expect("define vector");
    let vec_docs = 20_000u64;
    let mut lcg: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_f32 = move || {
        lcg ^= lcg << 13;
        lcg ^= lcg >> 7;
        lcg ^= lcg << 17;
        (lcg % 2000) as f32 / 1000.0 - 1.0
    };
    let start = Instant::now();
    db.write(|tx| {
        for i in 0..vec_docs {
            let mut bytes = Vec::with_capacity(384 * 4);
            for _ in 0..384 {
                bytes.extend_from_slice(&next_f32().to_le_bytes());
            }
            tx.put("bench_vec", format!("v{i:06}").as_bytes(), &bytes)?;
        }
        Ok(())
    })
    .expect("seed vectors");
    println!(
        "vector_seed_20kx384: {:.2}s ({vec_docs} docs in one tx)",
        start.elapsed().as_secs_f64()
    );
    let query: Vec<f32> = (0..384).map(|_| next_f32()).collect();
    let vec_queries = 20u64;
    let start = Instant::now();
    let mut vec_hits = 0usize;
    for _ in 0..vec_queries {
        vec_hits += db
            .search_vector("bench_vec", &query, None, 10)
            .expect("vector search")
            .len();
    }
    println!(
        "vector_top10_20kx384: {:.3} ms/query ({vec_queries} queries, {vec_hits} hits)",
        start.elapsed().as_secs_f64() * 1000.0 / vec_queries as f64
    );

    println!("stats: {:?}", db.stats().expect("stats"));
    let _ = std::fs::remove_dir_all(&dir);
}
