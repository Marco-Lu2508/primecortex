// T29 lint policy: example binary; expect/unwrap is the failure diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T1G scan-path micro-profile: tight-loop prefix scans over a
//! seeded 100-session x 1000-row dataset, in shapes the bench
//! matrix does not isolate (inline vs file refs, one big frame vs
//! per-session frames, count-only iteration floor).
//!
//! Run: `cargo run --release -p primecortex-db --example profile_scan_t1g`
//! Optional args: `<value_size> <inline_max> <big|session>`
//! (defaults: 200, 512, big — the bench matrix shape).

use std::time::Instant;

use primecortex_db::error::Error;
use primecortex_db::{Db, Durability, Key, Options};

type ProfResult = Result<(), Error>;

fn report(name: &str, elapsed_ns: f64, ops: f64) {
    println!(
        "SCANPROF {name:<28} {:>12.1} ns/op  {:>12.0} ops/s",
        elapsed_ns / ops,
        ops * 1e9 / elapsed_ns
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

fn value(i: u64, size: usize) -> Vec<u8> {
    let mut out = vec![(i % 251) as u8; size];
    if size >= 8 {
        out[..8].copy_from_slice(&i.to_le_bytes());
    }
    out
}

fn fresh_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pcx5-scanprof-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scanprof dir");
    dir
}

fn run(value_size: usize, inline_max: usize, big: bool) -> ProfResult {
    let dir = fresh_dir();
    let opts = || {
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false)
            .inline_max(inline_max)
    };
    let seed_one = |db: &Db, s: u64| -> ProfResult {
        let session = format!("s{s:03}");
        db.write(|tx| {
            for seq in 0..1_000u64 {
                let k = Key::new().str(&session).u64(seq).into_bytes();
                tx.put("kv", &k, &value(s * 1_000 + seq, value_size))?;
            }
            Ok(())
        })
    };
    {
        let db = Db::open(&dir, opts())?;
        if big {
            db.write(|tx| {
                for s in 0..100u64 {
                    let session = format!("s{s:03}");
                    for seq in 0..1_000u64 {
                        let k = Key::new().str(&session).u64(seq).into_bytes();
                        tx.put("kv", &k, &value(s * 1_000 + seq, value_size))?;
                    }
                }
                Ok(())
            })?;
        } else {
            for s in 0..100u64 {
                seed_one(&db, s)?;
            }
        }
        drop(db);
    }
    let db = Db::open(&dir, opts())?;
    let prefixes: Vec<Vec<u8>> = (0..100u64)
        .map(|s| Key::new().str(&format!("s{s:03}")).into_bytes())
        .collect();
    let mut rng = Rng(0x5CA1);
    let stream: Vec<usize> = (0..3_000).map(|_| (rng.next() % 100) as usize).collect();
    for &si in stream.iter().take(50) {
        std::hint::black_box(db.scan_prefix("kv", &prefixes[si])?.len());
    }
    let start = Instant::now();
    let mut rows = 0usize;
    for &si in &stream {
        rows += db.scan_prefix("kv", &prefixes[si])?.len();
    }
    std::hint::black_box(rows);
    report(
        "scan_prefix_1k",
        start.elapsed().as_nanos() as f64,
        stream.len() as f64,
    );
    let start = Instant::now();
    let mut cnt = 0usize;
    for &si in &stream {
        cnt += db.read(|r| Ok(r.count_prefix("kv", &prefixes[si])))?;
    }
    std::hint::black_box(cnt);
    report(
        "scan_count_prefix_1k",
        start.elapsed().as_nanos() as f64,
        stream.len() as f64,
    );
    // Second scan pass: stable frame-verified / cache-warm state.
    let start = Instant::now();
    let mut rows = 0usize;
    for &si in &stream {
        rows += db.scan_prefix("kv", &prefixes[si])?.len();
    }
    std::hint::black_box(rows);
    report(
        "scan_prefix_1k_pass2",
        start.elapsed().as_nanos() as f64,
        stream.len() as f64,
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn main() -> ProfResult {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value_size: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(200);
    let inline_max: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(512);
    let big = args.get(2).is_none_or(|a| a != "session");
    println!(
        "SCANPROF load1_before {} value_size={} inline_max={} shape={}",
        load1().trim(),
        value_size,
        inline_max,
        if big { "big" } else { "session" }
    );
    run(value_size, inline_max, big)?;
    println!("SCANPROF load1_after {}", load1().trim());
    Ok(())
}
