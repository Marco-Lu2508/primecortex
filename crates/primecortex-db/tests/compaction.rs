// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Compaction: seeded-workload round-trip, IoHook crash injection
//! between every compaction step, second-process visibility,
//! writer throttling, trash retry, and the soft watermark.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use primecortex_db::{Db, IoHook, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx2-compact-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// SplitMix64 seeded RNG for deterministic workloads.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

type Model = BTreeMap<(String, Vec<u8>), Vec<u8>>;

fn assert_model(db: &Db, model: &Model, tables: &[&str]) {
    for table in tables {
        let expected: Vec<(Vec<u8>, Vec<u8>)> = model
            .iter()
            .filter(|((t, _), _)| t == table)
            .map(|((_, k), v)| (k.clone(), v.clone()))
            .collect();
        let got = db.scan_prefix(table, b"").unwrap();
        assert_eq!(got, expected, "table {table}");
    }
}

#[test]
fn seeded_workload_values_identical_across_compaction() {
    let dir = temp_dir("workload");
    let opts = || Options::default().segment_bytes(4096).auto_compact(false);
    let mut model: Model = BTreeMap::new();
    let mut rng = Rng(0xC0FFEE);
    let mut pool: Vec<Vec<u8>> = (0..240u64)
        .map(|i| format!("k{i:04}").into_bytes())
        .collect();
    pool.extend((0..240u64).map(|i| format!("sess/{}/{i:03}", i % 4).into_bytes()));
    let tables = ["t1", "t2"];
    let db = Db::open(&dir, opts()).unwrap();
    for _ in 0..1500 {
        let table = tables[rng.below(2) as usize];
        let key = pool[rng.below(pool.len() as u64) as usize].clone();
        match rng.below(100) {
            0..=69 => {
                let len = rng.below(900) as usize;
                let value = vec![(rng.next() & 0xFF) as u8; len];
                db.put(table, &key, &value).unwrap();
                model.insert((table.into(), key), value);
            }
            70..=84 => {
                db.delete(table, &key).unwrap();
                model.remove(&(table.into(), key));
            }
            _ => {
                let prefix: &[u8] = match rng.below(3) {
                    0 => b"sess/1/",
                    1 => b"k01",
                    _ => b"sess/3/",
                };
                db.delete_prefix(table, prefix).unwrap();
                model.retain(|(t, k), _| !(t == table && k.starts_with(prefix)));
            }
        }
    }
    assert_model(&db, &model, &tables);
    let generation = db.stats().unwrap().generation;
    db.compact().unwrap();
    assert_eq!(db.stats().unwrap().generation, generation + 1);
    assert_model(&db, &model, &tables);
    drop(db);

    let db = Db::open(&dir, opts()).unwrap();
    assert_model(&db, &model, &tables);
    db.put("t1", b"after", b"compaction").unwrap();
    assert_eq!(
        db.get("t1", b"after").unwrap(),
        Some(b"compaction".to_vec())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// IoHook that fails the k-th physical step (write/sync/rename/
/// delete) once armed, recording step kinds in order.
#[derive(Default)]
struct StepHook {
    armed: AtomicBool,
    fail_at: AtomicU64,
    count: AtomicU64,
    kinds: Mutex<Vec<&'static str>>,
    /// When true, only selective-compaction steps count: writes and
    /// syncs to generation-2 segments, snapshot/MANIFEST renames for
    /// generation 2, and deletion of the replaced first segment.
    only_selective: AtomicBool,
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl StepHook {
    fn event(&self, kind: &'static str, relevant: bool) -> std::io::Result<()> {
        if !self.armed.load(Ordering::SeqCst) || !relevant {
            return Ok(());
        }
        let idx = self.count.fetch_add(1, Ordering::SeqCst);
        self.kinds.lock().unwrap().push(kind);
        if idx == self.fail_at.load(Ordering::SeqCst) {
            return Err(std::io::Error::other(format!("injected {kind} failure")));
        }
        Ok(())
    }

    fn relevant(&self, path: &Path) -> bool {
        if !self.only_selective.load(Ordering::SeqCst) {
            return true;
        }
        let name = file_name(path);
        name.starts_with("seg-000002-")
            || name == "MANIFEST"
            || name.starts_with("snap-000002-")
            || name == "seg-000001-000001.log"
    }
}

impl IoHook for StepHook {
    fn on_write(&self, segment: &Path, _offset: u64, _data: &[u8]) -> Option<std::io::Result<()>> {
        let relevant = self.relevant(segment);
        let result = self.event("write", relevant);
        if self.armed.load(Ordering::SeqCst) && relevant {
            Some(result)
        } else {
            None
        }
    }

    fn on_sync(&self, segment: &Path) -> std::io::Result<()> {
        self.event("sync", self.relevant(segment))
    }

    fn on_rename(&self, _from: &Path, to: &Path) -> std::io::Result<()> {
        self.event("rename", self.relevant(to))
    }

    fn on_delete(&self, path: &Path) -> std::io::Result<()> {
        self.event("delete", self.relevant(path))
    }
}

fn crash_fixture(dir: &Path, hook: Arc<StepHook>) -> (Db, Model) {
    let mut opts = Options::default().segment_bytes(2048).auto_compact(false);
    opts.io_hook = Some(hook);
    let db = Db::open(dir, opts).unwrap();
    let mut model: Model = BTreeMap::new();
    for i in 0..180u64 {
        let key = format!("k{i:04}").into_bytes();
        let value = vec![(i % 251) as u8; 150];
        db.put("t", &key, &value).unwrap();
        model.insert(("t".into(), key), value);
    }
    for i in 0..60u64 {
        let key = format!("k{i:04}").into_bytes();
        let value = vec![0xEEu8; 90];
        db.put("t", &key, &value).unwrap();
        model.insert(("t".into(), key), value);
    }
    for i in (0..180u64).filter(|i| i % 3 == 0) {
        let key = format!("k{i:04}").into_bytes();
        db.delete("t", &key).unwrap();
        model.remove(&("t".into(), key));
    }
    (db, model)
}

#[test]
fn crash_injection_between_every_compaction_step() {
    // Trial run: record every physical step kind compaction performs.
    let hook = Arc::new(StepHook {
        fail_at: AtomicU64::new(u64::MAX),
        ..Default::default()
    });
    let dir = temp_dir("crash-trial");
    let (db, model) = crash_fixture(&dir, hook.clone());
    hook.armed.store(true, Ordering::SeqCst);
    db.compact().unwrap();
    let kinds = hook.kinds.lock().unwrap().clone();
    drop(db);
    for expected in ["write", "sync", "rename", "delete"] {
        assert!(kinds.contains(&expected), "step {expected} in {kinds:?}");
    }
    let reopened = Db::open(&dir, Options::default()).unwrap();
    assert_model(&reopened, &model, &["t"]);
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);

    // Fail each step in turn; reopening must always be consistent
    // and complete (old or new generation, same logical values).
    for fail_at in 0..kinds.len() as u64 {
        let hook = Arc::new(StepHook {
            fail_at: AtomicU64::new(fail_at),
            ..Default::default()
        });
        let dir = temp_dir("crash-step");
        let (db, model) = crash_fixture(&dir, hook.clone());
        hook.count.store(0, Ordering::SeqCst);
        hook.armed.store(true, Ordering::SeqCst);
        let _ = db.compact();
        hook.armed.store(false, Ordering::SeqCst);
        drop(db);
        let db = Db::open(&dir, Options::default()).unwrap_or_else(|e| {
            panic!(
                "step {fail_at} ({}): reopen failed: {e:?}",
                kinds[fail_at as usize]
            )
        });
        assert_model(&db, &model, &["t"]);
        db.put("t", b"probe", b"ok").unwrap();
        assert_eq!(db.get("t", b"probe").unwrap(), Some(b"ok".to_vec()));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

const MP_KEYS: u64 = 6000;

fn mp_value(i: u64) -> Vec<u8> {
    let mut value = format!("v{i:06}-").into_bytes();
    value.resize(200, b'x');
    value
}

/// Child entry point: no-op unless PCX2_COMPACT_ROLE is set.
#[test]
fn compact_child_entry() {
    let Ok(role) = std::env::var("PCX2_COMPACT_ROLE") else {
        return;
    };
    let dir = std::env::var("PCX2_COMPACT_DIR").expect("child dir");
    if role == "stale" {
        // Deterministic race: catch-up disabled, resolve refs with an
        // early read, wait while the parent compacts and deletes the
        // old segments, then read keys in later (unopened) segments.
        let mut opts = Options::default()
            .segment_bytes(4096)
            .auto_compact(false)
            .read_catch_up(false);
        opts.cache_bytes = 0;
        let db = Db::open(&dir, opts).expect("stale child open");
        assert_eq!(
            db.get("t", b"early").expect("early read"),
            Some(vec![b'E'; 600])
        );
        let ready = std::env::var("PCX2_COMPACT_READY").expect("ready path");
        let go = std::env::var("PCX2_COMPACT_GO").expect("go path");
        std::fs::write(&ready, b"ready").unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !Path::new(&go).exists() {
            assert!(Instant::now() < deadline, "timed out waiting for go file");
            std::thread::sleep(Duration::from_millis(5));
        }
        for i in [0u64, 10, 20, 30, 35, 39] {
            let key = format!("k{i:02}");
            let value = db
                .get("t", key.as_bytes())
                .unwrap_or_else(|e| panic!("stale read of {key} after peer compaction: {e:?}"));
            assert_eq!(value, Some(vec![i as u8; 600]), "key {key}");
        }
        return;
    }
    let db = Db::open(&dir, Options::default()).expect("child open");
    match role.as_str() {
        "reader" => {
            let out = std::env::var("PCX2_COMPACT_OUT").expect("child out");
            let stop = std::env::var("PCX2_COMPACT_STOP").expect("stop path");
            let ready = std::env::var("PCX2_COMPACT_READY").expect("ready path");
            let initial_gen = db.stats().unwrap().generation;
            let mut prev_gen = initial_gen;
            // Signal readiness only after a first successful read round.
            assert_eq!(
                db.get("t", b"k000000").unwrap(),
                Some(mp_value(0)),
                "first reader read"
            );
            std::fs::write(&ready, b"ready").unwrap();
            let deadline = Instant::now() + Duration::from_secs(180);
            let mut seen_new_at: Option<u64> = None;
            let mut iter = 0u64;
            loop {
                assert!(
                    Instant::now() < deadline,
                    "reader never observed a generation newer than {initial_gen} \
                     (last seen {prev_gen}) -- compaction not visible to this process"
                );
                for skip in 0..3u64 {
                    let i = (iter * 3 + skip) % MP_KEYS;
                    let key = format!("k{i:06}");
                    let value = db.get("t", key.as_bytes()).unwrap();
                    assert_eq!(value, Some(mp_value(i)), "key {key} iter {iter}");
                }
                if iter.is_multiple_of(20) {
                    let generation = db.stats().unwrap().generation;
                    assert!(generation >= prev_gen, "generation went backwards");
                    prev_gen = generation;
                    if generation > initial_gen && seen_new_at.is_none() {
                        seen_new_at = Some(iter);
                    }
                }
                // Exit only after the writer signalled completion AND
                // this process observed the new generation itself,
                // then keep reading for a few more rounds.
                if let Some(first_seen) = seen_new_at
                    && Path::new(&stop).exists()
                    && iter >= first_seen + 30
                {
                    break;
                }
                iter += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut file = std::fs::File::create(&out).unwrap();
            file.write_all(db.stats().unwrap().generation.to_string().as_bytes())
                .unwrap();
        }
        other => panic!("unknown child role {other}"),
    }
}

fn spawn_reader(dir: &Path, out: &Path, stop: &Path, ready: &Path) -> Child {
    let exe = std::env::current_exe().expect("current exe");
    Command::new(exe)
        .arg("--exact")
        .arg("compact_child_entry")
        .arg("--nocapture")
        .env("PCX2_COMPACT_ROLE", "reader")
        .env("PCX2_COMPACT_DIR", dir)
        .env("PCX2_COMPACT_OUT", out)
        .env("PCX2_COMPACT_STOP", stop)
        .env("PCX2_COMPACT_READY", ready)
        .spawn()
        .expect("spawn reader")
}

#[test]
fn second_process_sees_new_generation_while_first_compacts() {
    let dir = temp_dir("mp");
    let db = Db::open(&dir, Options::default().auto_compact(false)).unwrap();
    let mut i = 0;
    while i < MP_KEYS {
        let batch_end = (i + 500).min(MP_KEYS);
        let start = i;
        db.write(|tx| {
            for j in start..batch_end {
                tx.put("t", format!("k{j:06}").as_bytes(), &mp_value(j))?;
            }
            Ok(())
        })
        .unwrap();
        i = batch_end;
    }
    let generation = db.stats().unwrap().generation;
    let out = dir.join("reader-generation.txt");
    let stop = dir.join("reader-stop.txt");
    let ready = dir.join("reader-ready.txt");
    let mut child = spawn_reader(&dir, &out, &stop, &ready);
    // Event-driven start: wait for the reader's ready file (bounded),
    // never a fixed sleep.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("reader exited before ready with {status}");
        }
        assert!(
            Instant::now() < deadline,
            "reader never became ready within 60s"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Twenty compactions back to back while the reader reads: any
    // stale-generation race window is hit repeatedly.
    for _ in 0..20 {
        db.compact().unwrap();
    }
    std::fs::write(&stop, b"stop").unwrap();
    let status = child.wait_with_output().unwrap();
    assert!(
        status.status.success(),
        "reader failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let seen: u64 = std::fs::read_to_string(&out)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(seen > generation, "reader saw gen {seen}, was {generation}");
    assert_eq!(seen, db.stats().unwrap().generation);
    for j in (0..MP_KEYS).step_by(997) {
        assert_eq!(
            db.get("t", format!("k{j:06}").as_bytes()).unwrap(),
            Some(mp_value(j))
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_reader_survives_peer_compaction_deterministic() {
    let dir = temp_dir("stale");
    let db = Db::open(
        &dir,
        Options::default().segment_bytes(4096).auto_compact(false),
    )
    .unwrap();
    db.put("t", b"early", &vec![b'E'; 600]).unwrap();
    for i in 0..40u64 {
        db.put("t", format!("k{i:02}").as_bytes(), &vec![i as u8; 600])
            .unwrap();
    }
    let ready = dir.join("stale-ready.txt");
    let go = dir.join("stale-go.txt");
    let exe = std::env::current_exe().expect("current exe");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("compact_child_entry")
        .arg("--nocapture")
        .env("PCX2_COMPACT_ROLE", "stale")
        .env("PCX2_COMPACT_DIR", &dir)
        .env("PCX2_COMPACT_READY", &ready)
        .env("PCX2_COMPACT_GO", &go)
        .spawn()
        .expect("spawn stale reader");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("stale reader exited early with {status}");
        }
        assert!(Instant::now() < deadline, "stale reader never became ready");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Compact (and delete every old segment) while the stale reader
    // holds only its in-memory refs to the old generation.
    db.compact().unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with("seg-000001-"),
            "old segment still present before go: {name}"
        );
    }
    std::fs::write(&go, b"go").unwrap();
    let status = child.wait_with_output().unwrap();
    assert!(
        status.status.success(),
        "stale reader failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    for i in [0u64, 10, 20, 30, 35, 39] {
        assert_eq!(
            db.get("t", format!("k{i:02}").as_bytes()).unwrap(),
            Some(vec![i as u8; 600])
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hook that fails segment deletes while armed (trash injection).
#[derive(Default)]
struct DeleteHook {
    fail: AtomicBool,
}

impl IoHook for DeleteHook {
    fn on_delete(&self, _path: &Path) -> std::io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected delete failure"));
        }
        Ok(())
    }
}

#[test]
fn trash_list_retried_on_reopen() {
    let dir = temp_dir("trash");
    let hook = Arc::new(DeleteHook::default());
    let mut opts = Options::default().segment_bytes(2048).auto_compact(false);
    opts.io_hook = Some(hook.clone());
    let db = Db::open(&dir, opts.clone()).unwrap();
    for i in 0..120u64 {
        db.put("t", format!("k{i:03}").as_bytes(), &[b'v'; 120])
            .unwrap();
    }
    hook.fail.store(true, Ordering::SeqCst);
    db.compact().unwrap();
    let stats = db.stats().unwrap();
    assert!(stats.trash_files > 0, "failed deletes recorded: {stats:?}");
    assert_eq!(db.get("t", b"k007").unwrap(), Some(vec![b'v'; 120]));
    drop(db);

    hook.fail.store(false, Ordering::SeqCst);
    let db = Db::open(&dir, opts).unwrap();
    assert_eq!(db.stats().unwrap().trash_files, 0);
    assert_eq!(db.get("t", b"k007").unwrap(), Some(vec![b'v'; 120]));
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with("seg-000001-"), "old segment left: {name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writer_throttle_engages_and_never_errors() {
    let dir = temp_dir("throttle");
    let opts = Options::default()
        .segment_bytes(4096)
        .auto_compact(false)
        .compact_hard_bytes(1024)
        .writer_throttle_ms(5);
    let db = Db::open(&dir, opts).unwrap();
    // Overwrite one key until the log is almost all dead bytes.
    for i in 0..200u64 {
        db.put("t", b"hot", &vec![(i % 251) as u8; 500]).unwrap();
    }
    let stats = db.stats().unwrap();
    assert!(
        stats.dead_bytes * 100 > stats.total_bytes * 75,
        "fixture over hard watermark: {stats:?}"
    );
    let before = stats.throttled_commits;
    let start = Instant::now();
    for i in 0..5u64 {
        db.put("t", b"hot", &vec![i as u8; 500]).unwrap();
    }
    let elapsed = start.elapsed();
    let after = db.stats().unwrap().throttled_commits;
    assert!(after >= before + 3, "throttle engaged: {before} -> {after}");
    assert!(elapsed >= Duration::from_millis(10), "slept: {elapsed:?}");
    assert_eq!(db.get("t", b"hot").unwrap(), Some(vec![4u8; 500]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seed four segments, then churn segment 1 (50% dead) and segment 2
/// (25% dead) via overwrites. Returns the model plus the first two
/// segment sizes.
fn selective_seed(dir: &Path) -> (Model, u64, u64) {
    let db = Db::open(
        dir,
        Options::default().segment_bytes(2048).auto_compact(false),
    )
    .unwrap();
    let mut model: Model = BTreeMap::new();
    for i in 0..48u64 {
        let key = format!("k{i:02}").into_bytes();
        let value = vec![i as u8; 150];
        db.put("t", &key, &value).unwrap();
        model.insert(("t".into(), key), value);
    }
    for i in 0..6u64 {
        let key = format!("k{i:02}").into_bytes();
        let value = vec![0xEEu8; 150];
        db.put("t", &key, &value).unwrap();
        model.insert(("t".into(), key), value);
    }
    for i in 12..15u64 {
        let key = format!("k{i:02}").into_bytes();
        let value = vec![0xDDu8; 150];
        db.put("t", &key, &value).unwrap();
        model.insert(("t".into(), key), value);
    }
    drop(db);
    let seg1_len = std::fs::metadata(dir.join("seg-000001-000001.log"))
        .unwrap()
        .len();
    let seg2_len = std::fs::metadata(dir.join("seg-000001-000002.log"))
        .unwrap()
        .len();
    (model, seg1_len, seg2_len)
}

fn selective_handle(dir: &Path, budget: u64, hook: Option<Arc<StepHook>>) -> Db {
    let mut opts = Options::default()
        .segment_bytes(2048)
        .compact_soft_bytes(1024)
        .compact_max_bytes_per_run(budget);
    opts.io_hook = hook.map(|h| h as Arc<dyn IoHook>);
    Db::open(dir, opts).unwrap()
}

#[test]
fn selective_rewrites_only_worst_segment_within_budget() {
    let dir = temp_dir("selective");
    let (mut model, seg1_len, _seg2_len) = selective_seed(&dir);
    let seg2_path = dir.join("seg-000001-000002.log");
    let seg2_before = std::fs::read(&seg2_path).unwrap();

    let db = selective_handle(&dir, seg1_len, None);
    assert_eq!(db.stats().unwrap().generation, 1);
    db.put("t", b"probe", b"trigger").unwrap();
    model.insert(("t".into(), b"probe".to_vec()), b"trigger".to_vec());
    // The commit-time selective run rewrote segment 1 only.
    assert_eq!(db.stats().unwrap().generation, 2);
    assert!(db.stats().unwrap().compactions >= 1);
    assert!(
        dir.join("seg-000002-000001.log").exists(),
        "rewritten segment exists"
    );
    assert!(
        !dir.join("seg-000001-000001.log").exists(),
        "replaced segment deleted"
    );
    assert_eq!(
        std::fs::read(&seg2_path).unwrap(),
        seg2_before,
        "segment 2 untouched within budget"
    );
    assert_model(&db, &model, &["t"]);
    drop(db);

    let db = Db::open(&dir, Options::default()).unwrap();
    assert_model(&db, &model, &["t"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn selective_crash_injection_between_every_step() {
    // Trial: record the selective run's physical steps.
    let hook = Arc::new(StepHook {
        fail_at: AtomicU64::new(u64::MAX),
        only_selective: AtomicBool::new(true),
        ..Default::default()
    });
    let dir = temp_dir("selcrash-trial");
    let (mut model, seg1_len, _) = selective_seed(&dir);
    let db = selective_handle(&dir, seg1_len, Some(hook.clone()));
    hook.armed.store(true, Ordering::SeqCst);
    db.put("t", b"probe", b"trigger").unwrap();
    model.insert(("t".into(), b"probe".to_vec()), b"trigger".to_vec());
    let kinds = hook.kinds.lock().unwrap().clone();
    assert_eq!(db.stats().unwrap().generation, 2, "trial selective ran");
    drop(db);
    for expected in ["write", "sync", "rename", "delete"] {
        assert!(kinds.contains(&expected), "step {expected} in {kinds:?}");
    }
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_model(&db, &model, &["t"]);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);

    for fail_at in 0..kinds.len() as u64 {
        let hook = Arc::new(StepHook {
            fail_at: AtomicU64::new(fail_at),
            only_selective: AtomicBool::new(true),
            ..Default::default()
        });
        let dir = temp_dir("selcrash-step");
        let (mut model, seg1_len, _) = selective_seed(&dir);
        let db = selective_handle(&dir, seg1_len, Some(hook.clone()));
        hook.count.store(0, Ordering::SeqCst);
        hook.armed.store(true, Ordering::SeqCst);
        // The trigger commit lands even when maintenance fails.
        db.put("t", b"probe", b"trigger").unwrap();
        model.insert(("t".into(), b"probe".to_vec()), b"trigger".to_vec());
        hook.armed.store(false, Ordering::SeqCst);
        drop(db);
        let db = Db::open(&dir, Options::default()).unwrap_or_else(|e| {
            panic!(
                "step {fail_at} ({}): reopen failed: {e:?}",
                kinds[fail_at as usize]
            )
        });
        assert_model(&db, &model, &["t"]);
        db.put("t", b"probe2", b"ok").unwrap();
        assert_eq!(db.get("t", b"probe2").unwrap(), Some(b"ok".to_vec()));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn selective_layout_replays_and_verifies_without_snapshot() {
    // DB-2: selective compaction writes fresh txids at the first
    // selected position, before unselected segments with older
    // txids. Positions are identity, so replay/verify must not
    // require global txid monotonicity across segment boundaries.
    let dir = temp_dir("sel-replay");
    let (mut model, seg1_len, _) = selective_seed(&dir);
    let db = selective_handle(&dir, seg1_len, None);
    db.put("t", b"probe", b"trigger").unwrap();
    model.insert(("t".into(), b"probe".to_vec()), b"trigger".to_vec());
    assert_eq!(db.stats().unwrap().generation, 2, "selective ran");
    let report = db.verify().unwrap();
    assert_eq!(
        report.first_corruption, None,
        "healthy selective layout must verify clean"
    );
    // A peer handle caught up before the next commit (exercises the
    // incremental txid check against the post-selective head).
    let peer = Db::open(&dir, Options::default()).unwrap();
    assert_model(&peer, &model, &["t"]);
    drop(db);
    drop(peer);

    // Remove the snapshot selective compaction wrote: full replay
    // must still succeed although every frame is intact.
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("snap-") && name.ends_with(".idx") {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    let db = Db::open(&dir, Options::default()).unwrap();
    assert_model(&db, &model, &["t"]);
    assert_eq!(db.verify().unwrap().first_corruption, None);
    let peer = Db::open(&dir, Options::default()).unwrap();
    db.put("t", b"after", b"post-selective").unwrap();
    model.insert(("t".into(), b"after".to_vec()), b"post-selective".to_vec());
    assert_eq!(
        peer.get("t", b"after").unwrap(),
        Some(b"post-selective".to_vec()),
        "peer catch-up accepts post-selective commits"
    );
    assert_model(&peer, &model, &["t"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// IoHook failing snapshot renames while armed (DB-3).
struct FailSnapRename {
    armed: AtomicBool,
}

impl IoHook for FailSnapRename {
    fn on_rename(&self, _from: &Path, to: &Path) -> std::io::Result<()> {
        let name = file_name(to);
        if self.armed.load(Ordering::SeqCst) && name.starts_with("snap-") {
            return Err(std::io::Error::other("injected snapshot rename failure"));
        }
        Ok(())
    }
}

#[test]
fn failed_selective_compaction_leaves_handle_state_unpoisoned() {
    // DB-3: when the snapshot store fails, selective compaction
    // aborted by restoring candidate.data (refs into the deleted
    // new segments). The same handle must keep serving the
    // pre-compaction refs exactly.
    let dir = temp_dir("sel-fail-snap");
    let hook = Arc::new(FailSnapRename {
        armed: AtomicBool::new(false),
    });
    let mut model: Model = BTreeMap::new();
    let seg0_len;
    {
        let db = Db::open(
            &dir,
            Options::default().segment_bytes(4096).auto_compact(false),
        )
        .unwrap();
        for i in 0..12u64 {
            let key = format!("a{i:02}").into_bytes();
            let value = vec![0xA0u8 + i as u8; 700];
            db.put("t", &key, &value).unwrap();
            model.insert(("t".into(), key), value);
        }
        // Churn the first keys so segment 0 is at least 25% dead.
        for i in 0..3u64 {
            let key = format!("a{i:02}").into_bytes();
            let value = vec![0xEEu8; 700];
            db.put("t", &key, &value).unwrap();
            model.insert(("t".into(), key), value);
        }
        drop(db);
        seg0_len = std::fs::metadata(dir.join("seg-000001-000001.log"))
            .unwrap()
            .len();
    }
    let mut opts = Options::default()
        .segment_bytes(4096)
        .compact_soft_bytes(1024)
        .compact_max_bytes_per_run(seg0_len);
    opts.io_hook = Some(hook.clone());
    let db = Db::open(&dir, opts).unwrap();
    let segments_before = db.stats().unwrap().segments;
    assert!(segments_before >= 2);
    hook.armed.store(true, Ordering::SeqCst);
    // Triggering commit lands; commit-time maintenance fails inside
    // selective compaction at the snapshot store.
    db.put("t", b"probe", b"trigger").unwrap();
    model.insert(("t".into(), b"probe".to_vec()), b"trigger".to_vec());
    hook.armed.store(false, Ordering::SeqCst);
    assert_eq!(
        db.stats().unwrap().generation,
        1,
        "failed selective compaction must not swap generation"
    );
    // Same-handle reads of file-backed (>512B) values whose refs
    // were candidates for rewrite must return the original bytes.
    assert_model(&db, &model, &["t"]);
    db.put("t", b"after", b"still-live").unwrap();
    assert_eq!(db.get("t", b"after").unwrap(), Some(b"still-live".to_vec()));
    drop(db);
    let db = Db::open(&dir, Options::default()).unwrap();
    model.insert(("t".into(), b"after".to_vec()), b"still-live".to_vec());
    assert_model(&db, &model, &["t"]);
    let _ = std::fs::remove_dir_all(&dir);
}
