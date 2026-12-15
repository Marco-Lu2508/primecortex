// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Vector search behaviour: cosine top-k, prefix filter, tie-breaks,
//! wrong-dimension and zero-vector rejection (counted in stats),
//! query edge cases, and reopen rebuild.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::{Db, Error, Options, TableDef, VectorDef};

static COUNTER: AtomicU64 = AtomicU64::new(0);
const DIMS: usize = 3;

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx2-dbvec-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &PathBuf) {
    let _ = std::fs::remove_dir_all(dir);
}

fn extract_vec(value: &[u8]) -> Option<Vec<f32>> {
    let parsed: serde_json::Value = serde_json::from_slice(value).ok()?;
    parsed
        .get("v")?
        .as_array()?
        .iter()
        .map(|item| item.as_f64().map(|f| f as f32))
        .collect()
}

fn define_vecs(db: &Db) {
    db.define(TableDef::new("vecs").with_vector(VectorDef::new(DIMS, extract_vec)))
        .unwrap();
}

fn encode(vector: &[f32]) -> Vec<u8> {
    format!("{{\"v\":{vector:?}}}").into_bytes()
}

fn hit_keys(results: &[(Vec<u8>, f32)]) -> Vec<Vec<u8>> {
    results.iter().map(|(key, _)| key.clone()).collect()
}

#[test]
fn cosine_topk_prefix_and_tie_break() {
    let dir = temp_dir("basic");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_vecs(&db);
    db.put("vecs", b"s1/exact", &encode(&[1.0, 0.0, 0.0]))
        .unwrap();
    db.put("vecs", b"s1/near", &encode(&[9.0, 1.0, 0.0]))
        .unwrap();
    db.put("vecs", b"s2/orth", &encode(&[0.0, 1.0, 0.0]))
        .unwrap();
    db.put("vecs", b"s2/opp", &encode(&[-1.0, 0.0, 0.0]))
        .unwrap();
    db.put("vecs", b"s2/tie-a", &encode(&[0.0, 0.0, 5.0]))
        .unwrap();
    db.put("vecs", b"s2/tie-b", &encode(&[0.0, 0.0, 2.0]))
        .unwrap();

    let hits = db.search_vector("vecs", &[1.0, 0.0, 0.0], None, 2).unwrap();
    assert_eq!(
        hit_keys(&hits),
        vec![b"s1/exact".to_vec(), b"s1/near".to_vec()],
        "{hits:?}"
    );
    assert!((hits[0].1 - 1.0).abs() < 1e-6, "{hits:?}");
    assert!(hits[0].1 > hits[1].1);

    // Full ranking ends with the opposite vector; scores descend.
    let all = db
        .search_vector("vecs", &[1.0, 0.0, 0.0], None, 10)
        .unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[5].0, b"s2/opp".to_vec());
    assert!(all.windows(2).all(|w| w[0].1 >= w[1].1), "{all:?}");

    // Prefix filter restricts to one session.
    let hits = db
        .search_vector("vecs", &[1.0, 0.0, 0.0], Some(b"s2/"), 10)
        .unwrap();
    assert!(hits.iter().all(|(key, _)| key.starts_with(b"s2/")));
    assert_eq!(hits[0].0, b"s2/orth".to_vec(), "{hits:?}"); // cosine 0, key-first among ties

    // Identical directions tie-break by ascending key.
    let ties = db.search_vector("vecs", &[0.0, 0.0, 1.0], None, 2).unwrap();
    assert_eq!(
        hit_keys(&ties),
        vec![b"s2/tie-a".to_vec(), b"s2/tie-b".to_vec()],
        "{ties:?}"
    );
    cleanup(&dir);
}

#[test]
fn wrong_dims_zero_and_missing_counted_in_stats() {
    let dir = temp_dir("reject");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_vecs(&db);
    db.put("vecs", b"good", &encode(&[1.0, 2.0, 3.0])).unwrap();
    db.put("vecs", b"short", &encode(&[1.0, 2.0])).unwrap();
    db.put("vecs", b"zero", &encode(&[0.0, 0.0, 0.0])).unwrap();
    db.put("vecs", b"novec", b"{\"x\":1}").unwrap();

    let stats = db.stats().unwrap();
    assert_eq!(stats.vector_wrong_dims, 1, "{stats:?}");
    assert_eq!(stats.vector_zero_vectors, 1, "{stats:?}");
    assert!(stats.vector_bytes > 0);

    let hits = db
        .search_vector("vecs", &[1.0, 2.0, 3.0], None, 10)
        .unwrap();
    assert_eq!(hit_keys(&hits), vec![b"good".to_vec()], "{hits:?}");

    // Updating a good doc to a wrong-dimensions value unindexes it.
    db.put("vecs", b"good", &encode(&[1.0])).unwrap();
    let hits = db
        .search_vector("vecs", &[1.0, 2.0, 3.0], None, 10)
        .unwrap();
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(db.stats().unwrap().vector_wrong_dims, 2);

    // Delete removes on the next valid vector too (reinsert works).
    db.put("vecs", b"good", &encode(&[3.0, 2.0, 1.0])).unwrap();
    assert!(db.delete("vecs", b"good").unwrap());
    let hits = db
        .search_vector("vecs", &[3.0, 2.0, 1.0], None, 10)
        .unwrap();
    assert!(hits.is_empty());
    cleanup(&dir);
}

#[test]
fn query_edge_cases_and_reopen() {
    let dir = temp_dir("edge");
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        define_vecs(&db);
        db.put("vecs", b"a", &encode(&[1.0, 0.0, 0.0])).unwrap();
        // Zero and wrong-dimension query vectors match nothing.
        assert!(
            db.search_vector("vecs", &[0.0, 0.0, 0.0], None, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.search_vector("vecs", &[1.0, 0.0], None, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.search_vector("vecs", &[1.0, 0.0, 0.0], None, 0)
                .unwrap()
                .is_empty()
        );
        // Missing vector definition / table are honest errors.
        db.define(TableDef::new("plain")).unwrap();
        db.put("plain", b"k", b"v").unwrap();
        assert!(matches!(
            db.search_vector("plain", &[1.0, 0.0, 0.0], None, 10),
            Err(Error::IndexNotFound(_))
        ));
        assert!(matches!(
            db.search_vector("nope", &[1.0, 0.0, 0.0], None, 10),
            Err(Error::TableNotFound(_))
        ));
    }
    {
        // Reopen + define rebuilds vectors from stored values.
        let db = Db::open(&dir, Options::default()).unwrap();
        define_vecs(&db);
        let hits = db
            .search_vector("vecs", &[2.0, 0.0, 0.0], None, 10)
            .unwrap();
        assert_eq!(hit_keys(&hits), vec![b"a".to_vec()]);
        assert!((hits[0].1 - 1.0).abs() < 1e-6);
    }
    cleanup(&dir);
}

/// SplitMix64 seeded RNG for the property-style workload below.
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

    fn component(&mut self) -> f32 {
        (self.below(9) as f32 - 4.0) * 0.5
    }
}

#[test]
fn vector_restored_from_snapshot_equals_rebuilt_property() {
    use std::collections::BTreeMap;

    let dir = temp_dir("restore");
    let mut rng = Rng(0xBEEF);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut apply_ops = |db: &Db, model: &mut BTreeMap<Vec<u8>, Vec<u8>>, count: u64| {
        for _ in 0..count {
            let key = format!("v{:02}", rng.below(40)).into_bytes();
            match rng.below(100) {
                0..=74 => {
                    let value = encode(&[rng.component(), rng.component(), rng.component()]);
                    db.put("vecs", &key, &value).unwrap();
                    model.insert(key, value);
                }
                75..=84 => {
                    // Wrong dimensions: counted, not indexed.
                    let value = encode(&[1.0, 2.0]);
                    db.put("vecs", &key, &value).unwrap();
                    model.insert(key, value);
                }
                85..=89 => {
                    let value = encode(&[0.0, 0.0, 0.0]);
                    db.put("vecs", &key, &value).unwrap();
                    model.insert(key, value);
                }
                _ => {
                    db.delete("vecs", &key).unwrap();
                    model.remove(&key);
                }
            }
        }
    };
    let (want_wrong, want_zero);
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        define_vecs(&db);
        apply_ops(&db, &mut model, 200);
        db.snapshot().unwrap();
        // Tail ops after the snapshot must reach the restored index.
        apply_ops(&db, &mut model, 120);
        let stats = db.stats().unwrap();
        want_wrong = stats.vector_wrong_dims;
        want_zero = stats.vector_zero_vectors;
    }

    // Reference: same final values, maintainer rebuilt from values.
    let ref_dir = temp_dir("restore-ref");
    let db_ref = Db::open(&ref_dir, Options::default()).unwrap();
    define_vecs(&db_ref);
    for (key, value) in &model {
        db_ref.put("vecs", key, value).unwrap();
    }

    // Restored: snapshot blob (+ counters) + tail delivery at define.
    let db = Db::open(&dir, Options::default()).unwrap();
    assert!(!db.stats().unwrap().snapshot_ignored);
    define_vecs(&db);
    for query in [[1.0f32, 0.2, 0.0], [0.0, 1.0, 0.3], [-1.0, 0.0, 0.5]] {
        let got = db.search_vector("vecs", &query, None, 10).unwrap();
        let want = db_ref.search_vector("vecs", &query, None, 10).unwrap();
        assert_eq!(
            got.len(),
            want.len(),
            "query {query:?}: {got:?} vs {want:?}"
        );
        for ((gk, gs), (wk, ws)) in got.iter().zip(want.iter()) {
            assert_eq!(gk, wk, "query {query:?}");
            assert!((gs - ws).abs() < 1e-6, "query {query:?} score {gs} vs {ws}");
        }
    }
    // Counters are historical (every rejected put counts), so the
    // restored values must equal the pre-reopen counters exactly --
    // a rebuild from final values would count fewer.
    let stats = db.stats().unwrap();
    assert_eq!(
        stats.vector_wrong_dims, want_wrong,
        "wrong-dims counter restored"
    );
    assert_eq!(
        stats.vector_zero_vectors, want_zero,
        "zero-vector counter restored"
    );
    drop(db);
    drop(db_ref);
    cleanup(&dir);
    cleanup(&ref_dir);
}
