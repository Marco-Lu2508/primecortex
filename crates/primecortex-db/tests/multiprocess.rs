// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Multi-process: the test binary re-execs itself (env var selects the
//! child role). 4 writers × 500 read-modify-write increments on one
//! counter key must total exactly 2000; readers observe monotonic
//! values; a writer killed mid-loop (`kill`, SIGKILL on Unix) leaves a
//! database containing only whole transactions.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use primecortex_db::{Db, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx1-db-mp-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_counter(db: &Db) -> u64 {
    db.get("counters", b"n")
        .unwrap()
        .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()))
        .unwrap_or(0)
}

fn increment_once(db: &Db) {
    db.write(|tx| {
        let cur = tx
            .get("counters", b"n")?
            .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()))
            .unwrap_or(0);
        tx.put("counters", b"n", &(cur + 1).to_le_bytes())
    })
    .unwrap();
}

/// Child entry point: no-op unless PCX1_DB_ROLE is set (normal test run).
#[test]
fn mp_child_entry() {
    let Ok(role) = std::env::var("PCX1_DB_ROLE") else {
        return;
    };
    let dir = std::env::var("PCX1_DB_DIR").expect("PCX1_DB_DIR set for child");
    let db = Db::open(&dir, Options::default()).expect("child open");
    match role.as_str() {
        "inc" => {
            let iters: u64 = std::env::var("PCX1_DB_ITERS")
                .unwrap_or_else(|_| "500".into())
                .parse()
                .unwrap();
            for _ in 0..iters {
                increment_once(&db);
            }
        }
        "inc_forever" => {
            let progress = std::env::var("PCX1_DB_PROGRESS").expect("progress path");
            let mut n = 0u64;
            loop {
                n += 1;
                let value_key = format!("k{n}");
                db.write(|tx| {
                    tx.put("counters", b"n", &n.to_le_bytes())?;
                    tx.put("rows", value_key.as_bytes(), format!("v{n}").as_bytes())
                })
                .unwrap();
                std::fs::write(&progress, n.to_string()).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        "reader" => {
            // Event-driven: read until the counter reaches the target
            // (PCX1_DB_ITERS carries the target value for this role),
            // bounded by a generous deadline with a clear message.
            let target: u64 = std::env::var("PCX1_DB_ITERS")
                .unwrap_or_else(|_| "900".into())
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(180);
            let mut prev = 0u64;
            loop {
                let cur = read_counter(&db);
                assert!(cur >= prev, "non-monotonic read: {cur} < {prev}");
                prev = cur;
                if cur >= target {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "reader never observed counter >= {target} (last {cur})"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        other => panic!("unknown child role {other}"),
    }
}

fn spawn_child(dir: &PathBuf, role: &str, iters: u64, extra: &[(&str, &str)]) -> Child {
    let exe = std::env::current_exe().expect("current exe");
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg("mp_child_entry")
        .arg("--nocapture")
        .env("PCX1_DB_ROLE", role)
        .env("PCX1_DB_DIR", dir)
        .env("PCX1_DB_ITERS", iters.to_string());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn child")
}

fn wait_success(child: Child) {
    let status = child.wait_with_output().expect("wait child");
    assert!(
        status.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

#[test]
fn four_processes_times_500_increments() {
    let dir = temp_dir("inc");
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(spawn_child(&dir, "inc", 500, &[]));
    }
    for child in children {
        wait_success(child);
    }
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(read_counter(&db), 2000);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mixed_readers_see_monotonic_values() {
    let dir = temp_dir("readers");
    let mut children = Vec::new();
    for _ in 0..3 {
        children.push(spawn_child(&dir, "inc", 300, &[]));
    }
    // Reader target = 3 writers x 300 increments: it reads until it
    // has observed the final counter value itself.
    children.push(spawn_child(&dir, "reader", 900, &[]));
    for child in children {
        wait_success(child);
    }
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(read_counter(&db), 900);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kill_writer_mid_loop_reopens_consistent() {
    let dir = temp_dir("kill");
    let progress = dir.join("progress.txt");
    let dir_str = dir.to_string_lossy().into_owned();
    let progress_str = progress.to_string_lossy().into_owned();
    let mut child = spawn_child(
        &dir,
        "inc_forever",
        0,
        &[("PCX1_DB_PROGRESS", &progress_str)],
    );
    let _ = &dir_str;

    // Wait until the writer reports at least 25 committed increments.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut reported = 0u64;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&progress) {
            reported = text.trim().parse().unwrap_or(0);
            if reported >= 25 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        reported >= 25,
        "writer never got going (reported={reported})"
    );

    child.kill().expect("kill writer");
    let _ = child.wait();

    let db = Db::open(&dir, Options::default()).unwrap();
    let n = read_counter(&db);
    // The kill may land after a commit but before its progress write:
    // counter is `reported` or `reported + 1`, and every key up to the
    // counter must exist with its whole-transaction value.
    assert!(
        n == reported || n == reported + 1,
        "counter {n} vs reported {reported}"
    );
    for i in 1..=n {
        let value = db.get("rows", format!("k{i}").as_bytes()).unwrap();
        assert_eq!(value, Some(format!("v{i}").into_bytes()), "row k{i}");
    }
    assert_eq!(
        db.get("rows", format!("k{}", n + 1).as_bytes()).unwrap(),
        None,
        "no partial transaction past the counter"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Poll `db` (opened before any writer started) until the counter
/// reaches `target`; returns the last value seen. Monotonicity is
/// asserted along the way.
fn poll_counter(db: &Db, target: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut prev = 0u64;
    loop {
        let cur = read_counter(db);
        assert!(cur >= prev, "non-monotonic read: {cur} < {prev}");
        prev = cur;
        if cur >= target {
            return cur;
        }
        assert!(
            Instant::now() < deadline,
            "never observed counter {target} (last {cur})"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn peer_sees_commit_right_after_writer_returns() {
    // The parent handle is opened before the writer child starts
    // and reads through the sequence fast path: every commit the
    // child returns from must become visible to the parent's next
    // reads (the sequence mismatch triggers catch-up).
    let dir = temp_dir("peer-visible");
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(read_counter(&db), 0);
    let child = spawn_child(&dir, "inc", 50, &[]);
    let seen = poll_counter(&db, 50);
    assert_eq!(seen, 50);
    wait_success(child);
    assert_eq!(read_counter(&db), 50);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn second_writer_appearing_mid_run_loses_nothing() {
    // A second writer process joins while the first is still
    // running (any single-writer fast path must disable itself in
    // favour of the file lock): the final counter must be the
    // exact sum, observed through a handle opened at the start.
    let dir = temp_dir("second-writer");
    let db = Db::open(&dir, Options::default()).unwrap();
    let first = spawn_child(&dir, "inc", 100, &[]);
    let midway = poll_counter(&db, 10);
    assert!(midway >= 10);
    let second = spawn_child(&dir, "inc", 100, &[]);
    wait_success(first);
    wait_success(second);
    assert_eq!(poll_counter(&db, 200), 200);
    let _ = std::fs::remove_dir_all(&dir);
}
