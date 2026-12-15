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
