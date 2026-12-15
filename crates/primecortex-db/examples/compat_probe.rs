//! Cross-version on-disk compat probe (T1G item 6): write a
//! database with one binary, verify it with another.
//!
//! Run: `cargo run --release -p primecortex-db --example compat_probe -- write <dir>`
//!      `cargo run --release -p primecortex-db --example compat_probe -- read <dir>`
//!
//! The dataset covers inline and file-sized values, overwrites,
//! deletes, prefix deletes, and an explicit snapshot, so every
//! ref shape (inline, file, snapshot position-only) is exercised
//! on reopen.

use primecortex_db::error::Error;
use primecortex_db::{Db, Options};

type ProfResult = Result<(), Error>;

fn value(i: u64, size: usize) -> Vec<u8> {
    let mut out = vec![(i % 251) as u8; size];
    if size >= 8 {
        out[..8].copy_from_slice(&i.to_le_bytes());
    }
    out
}

fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^ bytes.len() as u64
}

const SIZES: [usize; 5] = [20, 200, 2048, 20_480, 120_000];

fn key(i: u64) -> Vec<u8> {
    format!("k{i:06}").into_bytes()
}

fn write(dir: &std::path::Path) -> ProfResult {
    let db = Db::open(dir, Options::default())?;
    // Mixed sizes in per-size transactions, then overwrites, a
    // delete, and a prefix delete.
    for (si, size) in SIZES.iter().enumerate() {
        let base = si as u64 * 1_000;
        db.write(|tx| {
            for j in 0..50u64 {
                tx.put("kv", &key(base + j), &value(base + j, *size))?;
            }
            Ok(())
        })?;
    }
    db.write(|tx| {
        tx.put("kv", &key(7), &value(7, 200))?;
        tx.delete("kv", &key(1_007))?;
        tx.delete_prefix("kv", b"k0020")?;
        Ok(())
    })?;
    db.snapshot()?;
    db.flush()?;
    drop(db);
    println!("COMPAT-WRITE done");
    Ok(())
}

fn read(dir: &std::path::Path) -> ProfResult {
    let db = Db::open(dir, Options::default())?;
    let mut checked = 0usize;
    for (si, size) in SIZES.iter().enumerate() {
        let base = si as u64 * 1_000;
        for j in 0..50u64 {
            let i = base + j;
            if i == 1_007 || (2_000..2_100).contains(&i) {
                continue;
            }
            let expect = if i == 7 {
                value(7, 200)
            } else {
                value(i, *size)
            };
            let got = db
                .get("kv", &key(i))?
                .ok_or_else(|| Error::Codec(format!("missing key {i}")))?;
            if got != expect {
                return Err(Error::Codec(format!(
                    "value mismatch key {i}: {} vs {} bytes",
                    got.len(),
                    expect.len()
                )));
            }
            checked += 1;
        }
    }
    if db.get("kv", &key(1_007))?.is_some() {
        return Err(Error::Codec("deleted key still visible".into()));
    }
    let rows = db.scan_prefix("kv", b"k0020")?;
    if !rows.is_empty() {
        return Err(Error::Codec("prefix-deleted rows visible".into()));
    }
    let all = db.scan_prefix("kv", b"k")?;
    println!(
        "COMPAT-READ ok checked={checked} scan_rows={} checksum={:#x}",
        all.len(),
        all.iter().fold(0u64, |a, (_, v)| a ^ checksum(v))
    );
    Ok(())
}

fn main() -> ProfResult {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map_or("", String::as_str);
    let dir = args
        .get(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pcx-compat-probe"));
    match mode {
        "write" => {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            write(&dir)
        }
        "read" => read(&dir),
        other => Err(Error::Codec(format!(
            "usage: compat_probe <write|read> <dir> (got {other})"
        ))),
    }
}
