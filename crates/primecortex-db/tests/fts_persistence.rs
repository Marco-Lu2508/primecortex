// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Full-text index across the T1B persistence paths: snapshot,
//! writes after the snapshot (tail), compaction and reopen must
//! keep FTS results identical (no lost doc, no resurrected delete).

use std::collections::BTreeMap;

use primecortex_db::fts::FtsMode;
use primecortex_db::{Db, FtsDef, Options, TableDef};

fn plain_text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

#[test]
fn fts_survives_snapshot_compaction_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pcx-fts-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        for i in 0..200u32 {
            let text = format!("document number {i} about compaction and snapshots");
            db.put("docs", format!("k{i:04}").as_bytes(), text.as_bytes())
                .unwrap();
        }
        db.put("docs", b"special", "a unique zebra word".as_bytes())
            .unwrap();
        db.delete("docs", b"k0001").unwrap();
        db.snapshot().unwrap();
        db.put("docs", b"tail", "zebra after the snapshot".as_bytes())
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "before reopen: {hits:?}");
    }
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after reopen with snapshot: {hits:?}");
        let gone = db
            .search_text("docs", "number 1", FtsMode::And, None, 500)
            .unwrap();
        assert!(
            !gone.iter().any(|(k, _)| k == b"k0001"),
            "deleted doc resurrected"
        );
        db.compact().unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after compaction: {hits:?}");
    }
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after compaction + reopen: {hits:?}");
        let all = db
            .search_text("docs", "document", FtsMode::Or, None, 1000)
            .unwrap();
        assert_eq!(all.len(), 199, "200 docs minus one delete");
    }
    let _ = std::fs::remove_dir_all(&dir);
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
}

fn apply_random_ops(db: &Db, rng: &mut Rng, model: &mut BTreeMap<Vec<u8>, Vec<u8>>, count: u64) {
    const VOCAB: [&str; 6] = ["alpha", "beta", "gamma", "delta", "common", "zebra"];
    for _ in 0..count {
        let key = format!("d{:02}", rng.below(60)).into_bytes();
        if rng.below(100) < 70 {
            let words = 2 + rng.below(5);
            let text: Vec<&str> = (0..words)
                .map(|_| VOCAB[rng.below(VOCAB.len() as u64) as usize])
                .collect();
            let value = text.join(" ").into_bytes();
            db.put("docs", &key, &value).unwrap();
            model.insert(key, value);
        } else {
            db.delete("docs", &key).unwrap();
            model.remove(&key);
        }
    }
}

#[test]
fn fts_restored_from_snapshot_equals_rebuilt_property() {
    let dir = std::env::temp_dir().join(format!(
        "pcx-fts-restore-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rng = Rng(0x5EED);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        apply_random_ops(&db, &mut rng, &mut model, 300);
        db.snapshot().unwrap();
        // Tail ops after the snapshot must reach the restored index.
        apply_random_ops(&db, &mut rng, &mut model, 200);
    }

    // Reference: same final docs, maintainer rebuilt from values.
    let ref_dir = dir.with_extension("ref");
    let _ = std::fs::remove_dir_all(&ref_dir);
    let db_ref = Db::open(&ref_dir, Options::default()).unwrap();
    db_ref
        .define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
        .unwrap();
    for (key, value) in &model {
        db_ref.put("docs", key, value).unwrap();
    }

    // Restored: snapshot blob + tail delivery at define time.
    let db = Db::open(&dir, Options::default()).unwrap();
    assert!(!db.stats().unwrap().snapshot_ignored);
    db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
        .unwrap();

    for (query, mode, k) in [
        ("alpha", FtsMode::Or, 10usize),
        ("beta gamma", FtsMode::Or, 10),
        ("alpha beta", FtsMode::And, 10),
        ("zebra", FtsMode::Or, 10),
        ("common", FtsMode::Or, 1000),
    ] {
        let got = db.search_text("docs", query, mode, None, k).unwrap();
        let want = db_ref.search_text("docs", query, mode, None, k).unwrap();
        assert_eq!(got.len(), want.len(), "query {query}: {got:?} vs {want:?}");
        for ((gk, gs), (wk, ws)) in got.iter().zip(want.iter()) {
            assert_eq!(gk, wk, "query {query}");
            assert!((gs - ws).abs() < 1e-9, "query {query} score {gs} vs {ws}");
        }
    }
    drop(db);
    drop(db_ref);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&ref_dir);
}
