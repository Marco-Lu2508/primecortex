// T1I: the hash point index must mirror the ordered maps at
// every mutation site and after every wholesale state assembly
// (replay, snapshot load, hint apply, compaction). This test
// drives a deterministic mix of puts/overwrites/deletes/
// delete-prefixes across inline and file-backed values and
// checks point gets and full scans against a BTreeMap model
// after each assembly path.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Durability, Options};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pcx5-db-pointidx-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn value_for(iter: u64, i: u64, size: usize) -> Vec<u8> {
    let mut v = vec![(i % 251) as u8 + 1; size];
    let tag = format!("v{iter}-{i}");
    let n = tag.len().min(size);
    v[..n].copy_from_slice(&tag.as_bytes()[..n]);
    v
}

type Model = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

fn verify(db: &Db, model: &Model) {
    for (table, entries) in model {
        for (key, expected) in entries {
            let got = db.get(table, key).unwrap();
            assert_eq!(
                got.as_deref(),
                Some(expected.as_slice()),
                "get {table}/{:?}",
                String::from_utf8_lossy(key)
            );
        }
        // Absent probes: never-inserted keys and a prefix group
        // that delete-prefix may have emptied.
        for probe in [b"zz/absent".as_slice(), b"a/9999".as_slice()] {
            if !entries.contains_key(&probe.to_vec()) {
                assert_eq!(db.get(table, probe).unwrap(), None, "absent {probe:?}");
            }
        }
        let scanned = db.scan_prefix(table, b"").unwrap();
        let expected_scan: Vec<(Vec<u8>, Vec<u8>)> = entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(scanned, expected_scan, "scan {table}");
    }
}

#[test]
fn point_index_mirrors_model_across_assembly_paths() {
    let dir: &Path = &temp_dir("model");
    let opts = || {
        Options::default()
            .durability(Durability::Normal)
            .segment_bytes(4096)
            .auto_compact(false)
    };
    let mut model: Model = BTreeMap::new();
    model.insert("alpha".to_string(), BTreeMap::new());
    model.insert("beta".to_string(), BTreeMap::new());
    let tables = ["alpha", "beta"];
    let groups = ["a", "b", "c"];
    let sizes = [10usize, 600, 5000];
    let mut rng = Rng(0xC0FF_EE11_2233_4455);
    let mut iter = 0u64;

    let phase_ops = |db: &Db, model: &mut Model, rng: &mut Rng, iter: &mut u64, rounds: u64| {
        for _ in 0..rounds {
            *iter += 1;
            let table = tables[rng.below(2) as usize];
            let group = groups[rng.below(3) as usize];
            let i = rng.below(300);
            let key = format!("{group}/{i:04}").into_bytes();
            match rng.below(10) {
                0..=5 => {
                    let size = sizes[rng.below(3) as usize];
                    let value = value_for(*iter, i, size);
                    db.put(table, &key, &value).unwrap();
                    model.get_mut(table).unwrap().insert(key, value);
                }
                6..=7 => {
                    let existed = model.get_mut(table).unwrap().remove(&key).is_some();
                    assert_eq!(db.delete(table, &key).unwrap(), existed);
                }
                8 => {
                    let prefix = format!("{group}/").into_bytes();
                    let tbl = model.get_mut(table).unwrap();
                    let before = tbl.len();
                    tbl.retain(|k, _| !k.starts_with(&prefix));
                    let removed = (before - tbl.len()) as u64;
                    assert_eq!(
                        db.delete_prefix(table, &prefix).unwrap(),
                        removed,
                        "delete_prefix count"
                    );
                }
                _ => {
                    let expected = model[table].get(&key).cloned();
                    assert_eq!(db.get(table, &key).unwrap(), expected);
                }
            }
        }
    };

    // Phase 1: live apply paths (own commits, inline + file refs).
    {
        let db = Db::open(dir, opts()).unwrap();
        phase_ops(&db, &mut model, &mut rng, &mut iter, 600);
        verify(&db, &model);
    }
    // Phase 2: reopen (frame replay + hint-covered closed segments).
    {
        let db = Db::open(dir, opts()).unwrap();
        verify(&db, &model);
        phase_ops(&db, &mut model, &mut rng, &mut iter, 300);
        verify(&db, &model);
    }
    // Phase 3: snapshot load.
    {
        let db = Db::open(dir, opts()).unwrap();
        db.snapshot().unwrap();
        drop(db);
        let db = Db::open(dir, opts()).unwrap();
        verify(&db, &model);
    }
    // Phase 4: explicit compaction candidates (full rewrite).
    {
        let db = Db::open(dir, opts()).unwrap();
        db.compact().unwrap();
        verify(&db, &model);
        phase_ops(&db, &mut model, &mut rng, &mut iter, 300);
        verify(&db, &model);
        drop(db);
        let db = Db::open(dir, opts()).unwrap();
        verify(&db, &model);
    }
    let _ = std::fs::remove_dir_all(dir);
}
