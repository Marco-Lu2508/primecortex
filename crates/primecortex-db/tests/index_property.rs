// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Seeded property tests: FTS results vs a brute-force BM25
//! reference over the live docs, vector results vs a brute-force
//! cosine reference, and secondary-index results vs a filter over
//! the live rows. Randomness comes from a local splitmix64.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::fts::{FtsMode, tokenize};
use primecortex_db::{Db, FtsDef, IndexDef, Options, TableDef, VectorDef};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx2-dbprop-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &PathBuf) {
    let _ = std::fs::remove_dir_all(dir);
}

/// splitmix64: tiny seeded RNG (no external rand dependency).
struct SplitMix {
    state: u64,
}

impl SplitMix {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn unit_f32(&mut self) -> f32 {
        (self.next_u64() % 2000) as f32 / 1000.0 - 1.0
    }
}

fn plain_text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

// ---------------------------------------------------------------- FTS

const VOCAB: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "quick", "brown", "fox", "hello", "world", "schön", "schon",
    "café", "naïve", "straße", "strasse", "東京", "京都", "日本", "単語", "test", "search",
    "index", "rust", "token",
];

fn random_text(rng: &mut SplitMix) -> String {
    let count = 2 + rng.below(9);
    (0..count)
        .map(|_| VOCAB[rng.below(VOCAB.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Brute-force BM25 reference over the live-docs model.
fn reference_bm25(
    model: &BTreeMap<Vec<u8>, String>,
    query: &str,
    mode: FtsMode,
    prefix: Option<&[u8]>,
    k: usize,
) -> Vec<(Vec<u8>, f64)> {
    let terms: BTreeSet<String> = tokenize(query).into_iter().collect();
    if terms.is_empty() || model.is_empty() || k == 0 {
        return Vec::new();
    }
    // Per-doc term counts and lengths, and document frequencies.
    let mut counts: HashMap<&Vec<u8>, HashMap<String, u32>> = HashMap::new();
    let mut total_len: u64 = 0;
    let mut df: HashMap<String, u64> = HashMap::new();
    for (key, text) in model {
        let mut per_term: HashMap<String, u32> = HashMap::new();
        for token in tokenize(text) {
            *per_term.entry(token).or_insert(0) += 1;
        }
        for term in per_term.keys() {
            *df.entry(term.clone()).or_insert(0) += 1;
        }
        total_len += per_term.values().map(|c| u64::from(*c)).sum::<u64>();
        counts.insert(key, per_term);
    }
    let n = model.len() as f64;
    let avgdl = total_len as f64 / n;
    let (k1, b) = (1.2f64, 0.75f64);
    let mut out: Vec<(Vec<u8>, f64)> = Vec::new();
    'docs: for (key, per_term) in &counts {
        if let Some(prefix) = prefix
            && !key.starts_with(prefix)
        {
            continue;
        }
        let dl: u64 = per_term.values().map(|c| u64::from(*c)).sum();
        let norm = if avgdl > 0.0 {
            1.0 - b + b * dl as f64 / avgdl
        } else {
            1.0
        };
        let mut score = 0.0f64;
        let mut matched_any = false;
        for term in &terms {
            match per_term.get(term) {
                Some(&tf) => {
                    matched_any = true;
                    let df = *df.get(term).unwrap_or(&0) as f64;
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    let tf = f64::from(tf);
                    score += idf * tf * (k1 + 1.0) / (tf + k1 * norm);
                }
                None => {
                    if mode == FtsMode::And {
                        continue 'docs;
                    }
                }
            }
        }
        if matched_any {
            out.push((key.to_vec(), score));
        }
    }
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out.truncate(k);
    out
}

fn assert_fts_matches(db: &Db, model: &BTreeMap<Vec<u8>, String>) {
    let queries: [(&str, FtsMode, Option<&[u8]>, usize); 8] = [
        ("quick fox", FtsMode::Or, None, 10),
        ("quick fox", FtsMode::And, None, 10),
        ("schön café", FtsMode::Or, None, 5),
        ("京都 東京", FtsMode::Or, None, 7),
        ("hello", FtsMode::Or, Some(b"s1/"), 10),
        ("alpha beta", FtsMode::And, Some(b"s2/"), 3),
        ("missingword", FtsMode::Or, None, 10),
        ("strasse test", FtsMode::Or, None, 1000),
    ];
    for (query, mode, prefix, k) in queries {
        let got = db.search_text("docs", query, mode, prefix, k).unwrap();
        let want = reference_bm25(model, query, mode, prefix, k);
        assert_eq!(got.len(), want.len(), "{query} {mode:?} prefix={prefix:?}");
        for ((gk, gs), (wk, ws)) in got.iter().zip(want.iter()) {
            assert_eq!(gk, wk, "{query} {mode:?}");
            assert!((gs - ws).abs() < 1e-9, "{query}: got {gs} want {ws}");
        }
    }
}

#[test]
fn fts_matches_bm25_reference_under_random_updates() {
    let dir = temp_dir("fts");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
        .unwrap();
    let mut rng = SplitMix::new(0xC0FFEE);
    let mut model: BTreeMap<Vec<u8>, String> = BTreeMap::new();
    for op in 0..600 {
        match rng.below(100) {
            0..=59 => {
                let key = format!("s{}/doc{:03}", rng.below(3), rng.below(120)).into_bytes();
                let text = random_text(&mut rng);
                db.put("docs", &key, text.as_bytes()).unwrap();
                model.insert(key, text);
            }
            60..=84 => {
                let key = format!("s{}/doc{:03}", rng.below(3), rng.below(120)).into_bytes();
                db.delete("docs", &key).unwrap();
                model.remove(&key);
            }
            _ => {
                // Occasional prefix delete of one doc range.
                let prefix = format!("s{}/doc{:03}", rng.below(3), rng.below(12));
                db.delete_prefix("docs", prefix.as_bytes()).unwrap();
                model.retain(|key, _| !key.starts_with(prefix.as_bytes()));
            }
        }
        if op % 75 == 74 {
            assert_fts_matches(&db, &model);
        }
    }
    assert_fts_matches(&db, &model);
    assert!(db.stats().unwrap().fts_bytes > 0);
    cleanup(&dir);
}

// ------------------------------------------------------------- Vector

fn extract_vec(value: &[u8]) -> Option<Vec<f32>> {
    let parsed: serde_json::Value = serde_json::from_slice(value).ok()?;
    parsed
        .get("v")?
        .as_array()?
        .iter()
        .map(|item| item.as_f64().map(|f| f as f32))
        .collect()
}

fn encode(vector: &[f32]) -> Vec<u8> {
    format!("{{\"v\":{vector:?}}}").into_bytes()
}

/// Mirror of the maintainer's storage normalization (f32 scale), so
/// reference scores compare at tight tolerance.
fn normalized(vector: &[f32]) -> Vec<f32> {
    let mut out = vector.to_vec();
    let sum_sq: f64 = out.iter().map(|c| f64::from(*c) * f64::from(*c)).sum();
    let scale = (1.0 / sum_sq.sqrt()) as f32;
    for component in &mut out {
        *component *= scale;
    }
    out
}

fn reference_cosine(
    model: &BTreeMap<Vec<u8>, Vec<f32>>,
    query: &[f32],
    prefix: Option<&[u8]>,
    k: usize,
) -> Vec<(Vec<u8>, f32)> {
    if k == 0 || query.len() != 8 {
        return Vec::new();
    }
    let norm_sq: f64 = query.iter().map(|c| f64::from(*c) * f64::from(*c)).sum();
    if norm_sq == 0.0 {
        return Vec::new();
    }
    let q = normalized(query);
    let mut out: Vec<(Vec<u8>, f32)> = Vec::new();
    for (key, vector) in model {
        if let Some(prefix) = prefix
            && !key.starts_with(prefix)
        {
            continue;
        }
        let stored = normalized(vector);
        let dot: f64 = q
            .iter()
            .zip(stored.iter())
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .sum();
        out.push((key.clone(), dot as f32));
    }
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out.truncate(k);
    out
}

fn assert_vector_matches(db: &Db, model: &BTreeMap<Vec<u8>, Vec<f32>>, queries: &[Vec<f32>]) {
    for query in queries {
        for (prefix, k) in [(None, 5usize), (Some(b"s1/".as_slice()), 10), (None, 1000)] {
            let got = db.search_vector("vecs", query, prefix, k).unwrap();
            let want = reference_cosine(model, query, prefix, k);
            assert_eq!(got.len(), want.len(), "prefix={prefix:?} k={k}");
            for ((gk, gs), (wk, ws)) in got.iter().zip(want.iter()) {
                assert_eq!(gk, wk, "prefix={prefix:?} k={k}");
                assert!((gs - ws).abs() < 1e-6, "got {gs} want {ws}");
            }
        }
    }
}

#[test]
fn vector_matches_cosine_reference_under_random_updates() {
    let dir = temp_dir("vec");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(TableDef::new("vecs").with_vector(VectorDef::new(8, extract_vec)))
        .unwrap();
    let mut rng = SplitMix::new(0xBADC0DE);
    let queries: Vec<Vec<f32>> = (0..3)
        .map(|_| (0..8).map(|_| rng.unit_f32()).collect())
        .collect();
    let mut model: BTreeMap<Vec<u8>, Vec<f32>> = BTreeMap::new();
    for op in 0..400 {
        match rng.below(100) {
            0..=64 => {
                let key = format!("s{}/v{:02}", rng.below(3), rng.below(80)).into_bytes();
                let case = rng.below(10);
                let vector: Vec<f32> = if case <= 6 {
                    (0..8).map(|_| rng.unit_f32()).collect()
                } else if case <= 8 {
                    let dims = [5usize, 11][rng.below(2)];
                    (0..dims).map(|_| rng.unit_f32()).collect()
                } else {
                    vec![0.0; 8]
                };
                db.put("vecs", &key, &encode(&vector)).unwrap();
                if vector.len() == 8 && vector.iter().any(|c| *c != 0.0) {
                    model.insert(key, vector);
                } else {
                    model.remove(&key);
                }
            }
            _ => {
                let key = format!("s{}/v{:02}", rng.below(3), rng.below(80)).into_bytes();
                db.delete("vecs", &key).unwrap();
                model.remove(&key);
            }
        }
        if op % 50 == 49 {
            assert_vector_matches(&db, &model, &queries);
        }
    }
    assert_vector_matches(&db, &model, &queries);
    let stats = db.stats().unwrap();
    assert!(stats.vector_bytes > 0 && stats.vector_wrong_dims > 0 && stats.vector_zero_vectors > 0);
    cleanup(&dir);
}

// ------------------------------------------------------ Secondary index

fn kind_index(value: &[u8]) -> Vec<Vec<u8>> {
    let parsed: serde_json::Value = serde_json::from_slice(value).unwrap_or_default();
    match parsed.get("kind").and_then(|v| v.as_str()) {
        Some(kind) => vec![kind.as_bytes().to_vec()],
        None => Vec::new(),
    }
}

#[test]
fn secondary_index_matches_filter_over_live_rows() {
    let dir = temp_dir("idx");
    let db = Db::open(&dir, Options::default()).unwrap();
    db.define(TableDef::new("items").with_index(IndexDef::new("by_kind", kind_index)))
        .unwrap();
    const KINDS: &[&str] = &["fruit", "veg", "tool", "book"];
    let mut rng = SplitMix::new(0xFEED);
    let mut model: BTreeMap<Vec<u8>, (String, Vec<u8>)> = BTreeMap::new();
    let check = |db: &Db, model: &BTreeMap<Vec<u8>, (String, Vec<u8>)>| {
        for prefix in ["fruit", "veg", "t", ""] {
            let got = db
                .index_scan("items", "by_kind", prefix.as_bytes())
                .unwrap();
            let mut want: Vec<(Vec<u8>, Vec<u8>)> = model
                .iter()
                .filter(|(_, (kind, _))| kind.starts_with(prefix))
                .map(|(key, (_, value))| (key.clone(), value.clone()))
                .collect();
            want.sort_by(|a, b| {
                let ka = model[a.0.as_slice()].0.clone();
                let kb = model[b.0.as_slice()].0.clone();
                ka.cmp(&kb).then_with(|| a.0.cmp(&b.0))
            });
            assert_eq!(got, want, "prefix={prefix}");
        }
    };
    for op in 0..300 {
        let key = format!("i{:03}", rng.below(90)).into_bytes();
        if rng.below(100) < 70 {
            let kind = KINDS[rng.below(KINDS.len())].to_string();
            let value = format!("{{\"kind\":\"{kind}\",\"n\":{op}}}").into_bytes();
            db.put("items", &key, &value).unwrap();
            model.insert(key, (kind, value));
        } else {
            db.delete("items", &key).unwrap();
            model.remove(&key);
        }
        if op % 50 == 49 {
            check(&db, &model);
        }
    }
    check(&db, &model);
    cleanup(&dir);
}
