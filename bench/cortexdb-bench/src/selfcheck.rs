//! `--self-check` mode: every workload at tiny scale, asserting
//! CortexDB and SQLite agree on values, counts and FTS membership.
//! No timing assertions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Durability, Options};
use rusqlite::params;

use crate::BenchResult;
use crate::bench_contention::{COUNTER_TABLE, ROLE_ENV};
use crate::sqlite_side::SqliteVariant;
use crate::workload::{
    FTS_TABLE, KV_TABLE, fts_doc, fts_key, fts_key_index, fts_query, point_key, prefix_successor,
    scan_key, scan_prefix, scan_session, value_bytes,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh(base: &Path, tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("{tag}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn check(cond: bool, what: &str) -> BenchResult<()> {
    if cond {
        println!("self-check ok: {what}");
        Ok(())
    } else {
        Err(crate::err(std::io::Error::other(format!(
            "self-check FAILED: {what}"
        ))))
    }
}

/// Run all tiny-scale agreement checks under `base`.
pub fn run(base: &Path) -> BenchResult<()> {
    std::fs::create_dir_all(base)?;
    check_points(base)?;
    check_scans(base)?;
    check_fts(base)?;
    check_bulk(base)?;
    check_contention(base)?;
    println!("self-check: ALL PASS");
    Ok(())
}

fn check_points(base: &Path) -> BenchResult<()> {
    let n = 200u64;
    let size = 200usize;
    let cdir = fresh(base, "points-cortex");
    let db = Db::open(&cdir, crate::cortex::opts(Durability::Normal))?;
    crate::cortex::seed_points(&db, n, size, 50)?;
    let sdir = fresh(base, "points-sqlite");
    let conn = crate::sqlite_side::open(&sdir, "NORMAL", SqliteVariant::Default)?;
    crate::sqlite_side::seed_points(&conn, n, size, 50)?;
    let mut stmt = conn.prepare(&format!("SELECT v FROM {KV_TABLE} WHERE k = ?1"))?;
    let mut agree = true;
    for i in 0..n {
        let expected = value_bytes(i, size);
        let c = db.get(KV_TABLE, &point_key(i))?;
        let s = crate::sqlite_side::point_get(&mut stmt, &point_key(i))?;
        agree &= c.as_ref() == Some(&expected) && s.as_ref() == Some(&expected) && c == s;
    }
    drop(stmt);
    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&cdir);
    let _ = std::fs::remove_dir_all(&sdir);
    check(agree, "point put/get agreement (200 keys x 200 B)")
}

fn check_scans(base: &Path) -> BenchResult<()> {
    let sessions = 3u64;
    let per = 100u64;
    let cdir = fresh(base, "scans-cortex");
    let db = Db::open(&cdir, crate::cortex::opts(Durability::Normal))?;
    crate::cortex::seed_scans(&db, sessions, per, 200)?;
    let sdir = fresh(base, "scans-sqlite");
    let conn = crate::sqlite_side::open(&sdir, "NORMAL", SqliteVariant::Default)?;
    crate::sqlite_side::seed_scans(&conn, sessions, per, 200)?;
    let mut agree = true;
    for s in 0..sessions {
        let session = scan_session(s);
        let prefix = scan_prefix(&session);
        let crows = db.scan_prefix(KV_TABLE, &prefix)?;
        let hi = prefix_successor(&prefix)
            .ok_or_else(|| crate::err(std::io::Error::other("successor missing")))?;
        let mut stmt = conn.prepare(&format!(
            "SELECT v FROM {KV_TABLE} WHERE k >= ?1 AND k < ?2 ORDER BY k LIMIT 1000"
        ))?;
        let mut rows = stmt.query(params![prefix.clone(), hi])?;
        let mut srows = Vec::new();
        while let Some(row) = rows.next()? {
            srows.push(row.get::<_, Vec<u8>>(0)?);
        }
        drop(rows);
        drop(stmt);
        let expected: Vec<Vec<u8>> = (0..per)
            .map(|seq| value_bytes(s * per + seq, 200))
            .collect();
        let cvals: Vec<Vec<u8>> = crows.iter().map(|(_, v)| v.clone()).collect();
        agree &= cvals == expected
            && srows == expected
            && crows.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
                == (0..per)
                    .map(|seq| scan_key(&session, seq))
                    .collect::<Vec<_>>();
    }
    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&cdir);
    let _ = std::fs::remove_dir_all(&sdir);
    check(agree, "prefix scan agreement (3 sessions x 100 rows)")
}

fn check_fts(base: &Path) -> BenchResult<()> {
    let docs = 500u64;
    let cdir = fresh(base, "fts-cortex");
    let db = crate::cortex::open_with_fts(&cdir, Durability::Normal)?;
    crate::cortex::seed_fts(&db, docs)?;
    let sdir = fresh(base, "fts-sqlite");
    let conn = crate::sqlite_side::open(&sdir, "NORMAL", SqliteVariant::Default)?;
    crate::sqlite_side::seed_fts(&conn, docs)?;
    let query = fts_query(0);
    let chits = crate::cortex::fts_top10(&db, &query)?;
    let shits = crate::sqlite_side::fts_top10(&conn, &query)?;
    let all_contain = |hits: &[Vec<u8>]| {
        hits.iter().all(|k| {
            fts_key_index(k).is_some_and(|i| fts_doc(i).contains(crate::workload::FTS_TERM))
        })
    };
    let overlap = crate::bench_fts::overlap_of(&chits, &shits);
    let _ = fts_key(0);
    let _ = FTS_TABLE;
    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&cdir);
    let _ = std::fs::remove_dir_all(&sdir);
    check(
        chits.len() == 10 && shits.len() == 10 && all_contain(&chits) && all_contain(&shits),
        "FTS top-10 membership (10 hits each, all containing probe term)",
    )?;
    check(
        overlap >= 3,
        &format!("FTS top-10 overlap >= 3 (got {overlap})"),
    )
}

fn check_bulk(base: &Path) -> BenchResult<()> {
    let n = 1_000u64;
    let cdir = fresh(base, "bulk-cortex");
    let db = Db::open(&cdir, crate::cortex::opts(Durability::Normal))?;
    db.write(|tx| {
        for i in 0..n {
            tx.put(KV_TABLE, &point_key(i), &value_bytes(i, 200))?;
        }
        Ok(())
    })?;
    let sdir = fresh(base, "bulk-sqlite");
    let conn = crate::sqlite_side::open(&sdir, "NORMAL", SqliteVariant::Default)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    {
        let mut stmt = conn.prepare(&format!(
            "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
        ))?;
        for i in 0..n {
            stmt.execute(params![point_key(i), value_bytes(i, 200)])?;
        }
    }
    conn.execute_batch("COMMIT;")?;
    let count_sql: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {KV_TABLE}"), [], |r| {
        r.get(0)
    })?;
    let mut cmap = BTreeMap::new();
    for (k, v) in db.scan_prefix(KV_TABLE, b"k")? {
        cmap.insert(k, v);
    }
    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&cdir);
    let _ = std::fs::remove_dir_all(&sdir);
    check(
        cmap.len() as u64 == n && count_sql == n as i64,
        "bulk single-tx count agreement (1000 puts)",
    )
}

fn check_contention(_base: &Path) -> BenchResult<()> {
    // Two children x 25 increments per engine through the bench binary.
    let exe = std::env::current_exe()?;
    for engine in ["cortexdb", "sqlite"] {
        let dir = std::env::temp_dir().join(format!(
            "cortexdb-bench-selfcheck-contention-{engine}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        seed(engine, &dir)?;
        let mut children = Vec::new();
        for _ in 0..2 {
            let mut cmd = Command::new(&exe);
            cmd.env(ROLE_ENV, "inc")
                .env("CDB_BENCH_ENGINE", engine)
                .env("CDB_BENCH_DIR", &dir)
                .env("CDB_BENCH_ITERS", "25")
                .env("CDB_BENCH_VARIANT", "default");
            children.push(cmd.spawn()?);
        }
        for child in children {
            let out = child.wait_with_output()?;
            if !out.status.success() {
                return Err(crate::err(std::io::Error::other(format!(
                    "self-check contention child ({engine}) failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                ))));
            }
        }
        let final_value = read(engine, &dir)?;
        let _ = std::fs::remove_dir_all(&dir);
        check(
            final_value == 50,
            &format!("contention agreement ({engine} final=50)"),
        )?;
    }
    Ok(())
}

fn seed(engine: &str, dir: &Path) -> BenchResult<()> {
    if engine == "cortexdb" {
        let db = Db::open(dir, Options::default())?;
        db.put(COUNTER_TABLE, b"n", &0u64.to_le_bytes())?;
    } else {
        let conn = crate::sqlite_side::open(dir, "NORMAL", SqliteVariant::Default)?;
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {COUNTER_TABLE} (k BLOB PRIMARY KEY, v BLOB NOT NULL);"
        ))?;
        conn.execute(
            "INSERT INTO counters (k, v) VALUES (?1, ?2)",
            params![b"n".as_slice(), 0u64.to_le_bytes().as_slice()],
        )?;
    }
    Ok(())
}

fn read(engine: &str, dir: &Path) -> BenchResult<u64> {
    if engine == "cortexdb" {
        let db = Db::open(dir, Options::default())?;
        let v = db.get(COUNTER_TABLE, b"n")?;
        Ok(v.and_then(|b| {
            b.get(..8)
                .and_then(|x| x.try_into().ok())
                .map(u64::from_le_bytes)
        })
        .unwrap_or(0))
    } else {
        let conn = crate::sqlite_side::open(dir, "NORMAL", SqliteVariant::Default)?;
        let v: Vec<u8> = conn.query_row(
            "SELECT v FROM counters WHERE k = ?1",
            params![b"n".as_slice()],
            |r| r.get(0),
        )?;
        Ok(u64::from_le_bytes(v[..8].try_into().map_err(crate::err)?))
    }
}
