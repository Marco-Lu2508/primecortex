//! CortexDB side of the matrix: open helpers with the public API only
//! (`Db::open`, `define`, `put`/`get`/`scan_prefix`/`write`,
//! `search_text`, `flush`, `snapshot`, `compact`).

use std::path::Path;

use primecortex_db::{Db, Durability, FtsDef, FtsMode, Options, TableDef};

use crate::BenchResult;
use crate::workload::{FTS_TABLE, KV_TABLE};

/// Re-exported so bench rows name the mode exactly as the API does.
pub use primecortex_db::FtsMode as SearchMode;

/// Open options for a bench handle (production defaults except where
/// the row dictates otherwise).
#[must_use]
pub fn opts(durability: Durability) -> Options {
    Options::default().durability(durability)
}

/// Open a fresh CortexDB at `dir` and register the FTS table.
pub fn open_with_fts(dir: &Path, durability: Durability) -> BenchResult<Db> {
    let db = Db::open(dir, opts(durability))?;
    db.define(fts_table_def())?;
    Ok(db)
}

/// The FTS table definition shared by bench seeding and queries.
#[must_use]
pub fn fts_table_def() -> TableDef {
    TableDef::new(FTS_TABLE).with_fts(FtsDef::new(|value: &[u8]| {
        String::from_utf8_lossy(value).into_owned()
    }))
}

/// Seed `count` point rows (`point_key`/`value_bytes(size)`) in
/// `batch`-sized write transactions. Untimed setup.
pub fn seed_points(db: &Db, count: u64, size: usize, batch: u64) -> BenchResult<()> {
    let mut done = 0u64;
    while done < count {
        let end = (done + batch).min(count);
        let from = done;
        db.write(|tx| {
            for i in from..end {
                tx.put(
                    KV_TABLE,
                    &crate::workload::point_key(i),
                    &crate::workload::value_bytes(i, size),
                )?;
            }
            Ok(())
        })?;
        done = end;
    }
    Ok(())
}

/// Seed `sessions × rows_per` prefix-scan rows of 200-byte values.
pub fn seed_scans(db: &Db, sessions: u64, rows_per: u64, size: usize) -> BenchResult<()> {
    db.write(|tx| {
        for s in 0..sessions {
            let session = crate::workload::scan_session(s);
            for seq in 0..rows_per {
                tx.put(
                    KV_TABLE,
                    &crate::workload::scan_key(&session, seq),
                    &crate::workload::value_bytes(s * rows_per + seq, size),
                )?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Seed `docs` FTS documents in one transaction.
pub fn seed_fts(db: &Db, docs: u64) -> BenchResult<()> {
    db.write(|tx| {
        for i in 0..docs {
            tx.put(
                FTS_TABLE,
                &crate::workload::fts_key(i),
                crate::workload::fts_doc(i).as_bytes(),
            )?;
        }
        Ok(())
    })?;
    Ok(())
}

/// CortexDB side of the FTS assertion row: top-10 keys for `query`.
pub fn fts_top10(db: &Db, query: &str) -> BenchResult<Vec<Vec<u8>>> {
    let hits = db.search_text(FTS_TABLE, query, FtsMode::Or, None, 10)?;
    Ok(hits.into_iter().map(|(key, _score)| key).collect())
}

/// Silence unused-import warnings when only some rows use a helper.
#[must_use]
pub fn kv_table() -> &'static str {
    KV_TABLE
}
