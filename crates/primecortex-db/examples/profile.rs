// T29 lint policy: example binary; expect/unwrap is the failure diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Release profiling mode (T1E): phase breakdown for the T1D target
//! rows. Microbenchmarks isolate syscall/CPU phases (flock, metadata,
//! open, write, sync, encode, CRC, map inserts); end-to-end variants
//! A/B the public API (catch-up on/off, closure-only bulk, Full vs
//! Normal). Prints `PROFILE <name> <ns_per_op> ns/op` lines.
//!
//! Run: `cargo run --release -p primecortex-db --example profile`
//! (T1F phase splits: `--example profile_t1f` companion.)

use std::time::Instant;

use primecortex_db::codec::frame::{Op, encode_frame_into};
use primecortex_db::error::Error;
use primecortex_db::fts::FtsMode;
use primecortex_db::{Db, Durability, FtsDef, Key, Options, TableDef};

type ProfResult = Result<(), Error>;

fn report(name: &str, elapsed_ns: f64, ops: f64) {
    println!(
        "PROFILE {name:<28} {:>12.1} ns/op  {:>14.0} ops/s",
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
    let dir = std::env::temp_dir().join(format!("pcx3-profile-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create profile dir");
    dir
}

fn single_put(dir: &std::path::Path, durability: Durability, n: u64) -> ProfResult {
    let db = Db::open(dir, Options::default().durability(durability))?;
    for _ in 0..200u64 {
        db.put("kv", &key(0), &value(0, 200))?;
    }
    let start = Instant::now();
    for i in 0..n {
        db.put("kv", &key(i), &value(i, 200))?;
    }
    let elapsed = start.elapsed().as_nanos() as f64;
    let label = match durability {
        Durability::Full => "single_put_full_200b",
        Durability::Normal => "single_put_normal_200b",
    };
    report(label, elapsed, n as f64);
    if durability == Durability::Normal {
        let start = Instant::now();
        db.flush()?;
        report(
            "flush_after_normal_puts",
            start.elapsed().as_nanos() as f64,
            1.0,
        );
    }
    drop(db);
    Ok(())
}

fn bulk(dir: &std::path::Path, n: u64) -> ProfResult {
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false),
    )?;
    // Closure-only cost: puts run, then the tx aborts (nothing encoded).
    let start = Instant::now();
    let aborted = db.write(|tx| {
        for i in 0..n {
            tx.put("kv", &key(i), &value(i, 200))?;
        }
        Err::<(), Error>(Error::Codec("profile abort".into()))
    });
    assert!(aborted.is_err());
    report(
        "bulk_closure_only_aborted",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );
    // Full bulk cost: closure + encode + CRC + write + apply.
    let start = Instant::now();
    db.write(|tx| {
        for i in 0..n {
            tx.put("kv", &key(i), &value(i, 200))?;
        }
        Ok(())
    })?;
    report(
        "bulk_one_tx_total",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );
    drop(db);
    // Encode-only over a prebuilt op list of the same shape.
    let ops: Vec<Op> = (0..n).map(|i| Op::put(1, key(i), value(i, 200))).collect();
    let mut out: Vec<u8> = Vec::with_capacity(64 * 1024 * 1024);
    let mut scratch: Vec<u8> = Vec::with_capacity(64 * 1024 * 1024);
    let start = Instant::now();
    let locs = encode_frame_into(&mut out, &mut scratch, 1, &ops)?;
    std::hint::black_box(locs.len());
    report(
        "bulk_encode_only",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );
    Ok(())
}

fn gets(dir: &std::path::Path, size: usize, seeded: u64, queries: u64) -> ProfResult {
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
                tx.put("kv", &field_key(i), &value(i, size))?;
            }
            Ok(())
        })?;
        done = end;
    }
    drop(db);
    let mut rng = Rng(0xC0FFEE);
    let stream: Vec<u64> = (0..queries).map(|_| rng.next() % seeded).collect();
    for catch_up in [true, false] {
        let db = Db::open(
            dir,
            Options::default()
                .durability(Durability::Normal)
                .auto_compact(false)
                .read_catch_up(catch_up),
        )?;
        for &idx in stream.iter().take(200) {
            std::hint::black_box(db.get("kv", &field_key(idx))?);
        }
        let start = Instant::now();
        let mut bytes = 0usize;
        for &idx in &stream {
            bytes += db.get("kv", &field_key(idx))?.map_or(0, |v| v.len());
        }
        std::hint::black_box(bytes);
        let label = format!(
            "point_get_{}b_catchup_{}",
            size,
            if catch_up { "on" } else { "off" }
        );
        report(&label, start.elapsed().as_nanos() as f64, queries as f64);
        drop(db);
    }
    Ok(())
}

fn field_key(i: u64) -> Vec<u8> {
    key(i)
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
    report(
        "scan_prefix_1k_200b",
        start.elapsed().as_nanos() as f64,
        n as f64,
    );
    drop(db);
    Ok(())
}

fn fts(dir: &std::path::Path) -> ProfResult {
    let db = Db::open(
        dir,
        Options::default()
            .durability(Durability::Normal)
            .auto_compact(false),
    )?;
    db.define(TableDef::new("docs").with_fts(FtsDef::new(|value: &[u8]| {
        String::from_utf8_lossy(value).into_owned()
    })))?;
    const TOPICS: [&str; 10] = [
        "orbit", "garden", "kernel", "harbor", "meadow", "vector", "lantern", "quartz", "willow",
        "summit",
    ];
    let docs = 100_000u64;
    db.write(|tx| {
        for i in 0..docs {
            let topic = TOPICS[(i as usize) % TOPICS.len()];
            let filler = TOPICS[((i / 10) as usize) % TOPICS.len()];
            let mut doc =
                format!("{topic} {filler} common words document number {i} alpha beta gamma ");
            if i % 2 == 0 {
                let reps = 5 - ((i / 2) % 5) as usize;
                for _ in 0..reps {
                    doc.push_str("quokka ");
                }
            }
            doc.push_str("quick brown fox jumps");
            tx.put("docs", format!("doc{i:06}").as_bytes(), doc.as_bytes())?;
        }
        Ok(())
    })?;
    for q in ["quokka orbit", "quokka"] {
        for _ in 0..5 {
            std::hint::black_box(db.search_text("docs", q, FtsMode::Or, None, 10)?.len());
        }
        let n = 300u64;
        let start = Instant::now();
        let mut hits = 0usize;
        for _ in 0..n {
            hits += db.search_text("docs", q, FtsMode::Or, None, 10)?.len();
        }
        std::hint::black_box(hits);
        let label = format!("fts_top10_{}", q.replace(' ', "_"));
        report(&label, start.elapsed().as_nanos() as f64, n as f64);
    }
    drop(db);
    Ok(())
}

fn main() -> ProfResult {
    println!("PROFILE load1_before {}", load1().trim());
    let base = fresh_dir("all");
    single_put(&base.join("single-normal"), Durability::Normal, 20_000)?;
    single_put(&base.join("single-full"), Durability::Full, 2_000)?;
    bulk(&base.join("bulk"), 200_000)?;
    gets(&base.join("gets-200"), 200, 200_000, 50_000)?;
    gets(&base.join("gets-2k"), 2048, 100_000, 20_000)?;
    scans(&base.join("scans"))?;
    fts(&base.join("fts"))?;
    println!("PROFILE load1_after {}", load1().trim());
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
