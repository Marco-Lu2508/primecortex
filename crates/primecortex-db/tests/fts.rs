// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Full-text search behaviour: diacritic folding both directions,
//! CJK bigrams, AND vs OR, prefix filter, top-k tie-breaks, reopen
//! rebuild, and multi-process visibility after catch-up.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use primecortex_db::fts::FtsMode;
use primecortex_db::{Db, Error, FtsDef, Options, TableDef};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcx2-dbfts-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &PathBuf) {
    let _ = std::fs::remove_dir_all(dir);
}

fn plain_text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

fn define_docs(db: &Db) {
    db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
        .unwrap();
}

fn hit_keys(results: &[(Vec<u8>, f64)]) -> Vec<Vec<u8>> {
    results.iter().map(|(key, _)| key.clone()).collect()
}

#[test]
fn language_folding_both_directions() {
    let dir = temp_dir("lang");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"plain", "schon gut und ruhig".as_bytes())
        .unwrap();
    db.put("docs", b"umlaut", "schön warm heute".as_bytes())
        .unwrap();
    db.put("docs", b"street", "Die Straße ist lang".as_bytes())
        .unwrap();
    db.put("docs", b"cafe", "café au lait".as_bytes()).unwrap();

    // Plain query finds umlaut doc and vice versa.
    let hits = db
        .search_text("docs", "schön", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hit_keys(&hits).contains(&b"plain".to_vec()), "{hits:?}");
    assert!(hit_keys(&hits).contains(&b"umlaut".to_vec()), "{hits:?}");
    let hits = db
        .search_text("docs", "schon", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hit_keys(&hits).contains(&b"umlaut".to_vec()), "{hits:?}");

    // ß folds to ss in both directions, case-insensitively.
    for query in ["strasse", "STRASSE", "straße"] {
        let hits = db
            .search_text("docs", query, FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hit_keys(&hits), vec![b"street".to_vec()], "{query}");
    }

    // café in the doc, cafe in the query.
    let hits = db
        .search_text("docs", "cafe", FtsMode::Or, None, 10)
        .unwrap();
    assert_eq!(hit_keys(&hits), vec![b"cafe".to_vec()]);
    cleanup(&dir);
}

#[test]
fn cjk_bigram_matches() {
    let dir = temp_dir("cjk");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"tokyo", "東京都は大きい".as_bytes())
        .unwrap();
    db.put("docs", b"kyoto", "京都".as_bytes()).unwrap();
    db.put("docs", b"one", "京".as_bytes()).unwrap();

    // 京都 is an overlapping bigram of 東京都.
    let hits = db
        .search_text("docs", "京都", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hit_keys(&hits).contains(&b"tokyo".to_vec()), "{hits:?}");
    assert!(hit_keys(&hits).contains(&b"kyoto".to_vec()), "{hits:?}");

    // 東京都 as the query finds the 京都 doc (shared bigram 京都).
    let hits = db
        .search_text("docs", "東京都", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hit_keys(&hits).contains(&b"kyoto".to_vec()), "{hits:?}");

    // A single CJK char is a unigram and finds the single-char doc.
    let hits = db.search_text("docs", "京", FtsMode::Or, None, 10).unwrap();
    assert_eq!(hit_keys(&hits), vec![b"one".to_vec()]);
    cleanup(&dir);
}

#[test]
fn and_vs_or_prefix_and_tie_break() {
    let dir = temp_dir("modes");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"s1/both", b"alpha beta gamma").unwrap();
    db.put("docs", b"s1/only", b"alpha delta").unwrap();
    db.put("docs", b"s2/both", b"alpha beta").unwrap();
    db.put("docs", b"s2/tie-a", b"identical words here")
        .unwrap();
    db.put("docs", b"s2/tie-b", b"identical words here")
        .unwrap();

    // OR finds partial matches; AND requires every query term.
    let or_hits = db
        .search_text("docs", "alpha beta", FtsMode::Or, None, 10)
        .unwrap();
    assert_eq!(or_hits.len(), 3, "{or_hits:?}");
    let and_hits = db
        .search_text("docs", "alpha beta", FtsMode::And, None, 10)
        .unwrap();
    assert_eq!(hit_keys(&and_hits).len(), 2, "{and_hits:?}");
    assert!(!hit_keys(&and_hits).contains(&b"s1/only".to_vec()));

    // Scores come back descending.
    assert!(and_hits.windows(2).all(|w| w[0].1 >= w[1].1));

    // Prefix filter restricts to one session's keys.
    let hits = db
        .search_text("docs", "alpha beta", FtsMode::And, Some(b"s1/"), 10)
        .unwrap();
    assert_eq!(hit_keys(&hits), vec![b"s1/both".to_vec()]);

    // Equal scores tie-break by ascending key; k=1 keeps the first.
    let ties = db
        .search_text("docs", "identical", FtsMode::Or, None, 10)
        .unwrap();
    assert_eq!(
        hit_keys(&ties),
        vec![b"s2/tie-a".to_vec(), b"s2/tie-b".to_vec()]
    );
    assert_eq!(ties[0].1, ties[1].1);
    let top1 = db
        .search_text("docs", "identical", FtsMode::Or, None, 1)
        .unwrap();
    assert_eq!(hit_keys(&top1), vec![b"s2/tie-a".to_vec()]);
    cleanup(&dir);
}

#[test]
fn empty_query_k0_and_missing_fts() {
    let dir = temp_dir("empty");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"a", b"hello world").unwrap();
    for query in ["", "   ", "!!!"] {
        let hits = db
            .search_text("docs", query, FtsMode::Or, None, 10)
            .unwrap();
        assert!(hits.is_empty(), "{query:?} -> {hits:?}");
    }
    let hits = db
        .search_text("docs", "hello", FtsMode::Or, None, 0)
        .unwrap();
    assert!(hits.is_empty());

    // A table without an FTS definition is an honest error.
    db.define(TableDef::new("plain")).unwrap();
    db.put("plain", b"k", b"hello").unwrap();
    assert!(matches!(
        db.search_text("plain", "hello", FtsMode::Or, None, 10),
        Err(Error::IndexNotFound(_))
    ));
    assert!(matches!(
        db.search_text("nope", "hello", FtsMode::Or, None, 10),
        Err(Error::TableNotFound(_))
    ));
    cleanup(&dir);
}

#[test]
fn update_delete_prefix_reopen_and_stats() {
    let dir = temp_dir("upd");
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        define_docs(&db);
        db.put("docs", b"keep", b"the quick brown fox").unwrap();
        db.put("docs", b"gone", b"quick silver quick").unwrap();
        db.put("docs", b"move", b"before picture").unwrap();

        // Update = delete + insert: stale terms stop matching.
        db.put("docs", b"move", b"after picture").unwrap();
        let hits = db
            .search_text("docs", "before", FtsMode::Or, None, 10)
            .unwrap();
        assert!(hits.is_empty(), "{hits:?}");
        let hits = db
            .search_text("docs", "after", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hit_keys(&hits), vec![b"move".to_vec()]);

        assert!(db.delete("docs", b"gone").unwrap());
        let hits = db
            .search_text("docs", "silver", FtsMode::Or, None, 10)
            .unwrap();
        assert!(hits.is_empty());
        assert!(db.stats().unwrap().fts_bytes > 0);
    }
    {
        // Reopen + define rebuilds the index from stored values.
        let db = Db::open(&dir, Options::default()).unwrap();
        define_docs(&db);
        let hits = db
            .search_text("docs", "quick", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hit_keys(&hits), vec![b"keep".to_vec()]);
        // Prefix delete removes the doc from search too.
        assert_eq!(db.delete_prefix("docs", b"keep").unwrap(), 1);
        let hits = db
            .search_text("docs", "quick", FtsMode::Or, None, 10)
            .unwrap();
        assert!(hits.is_empty());
    }
    cleanup(&dir);
}

/// Child entry point: no-op unless PCX2_FTS_ROLE is set.
#[test]
fn fts_child_entry() {
    let Ok(role) = std::env::var("PCX2_FTS_ROLE") else {
        return;
    };
    assert_eq!(role, "write");
    let dir = std::env::var("PCX2_FTS_DIR").expect("dir");
    let db = Db::open(&dir, Options::default()).expect("child open");
    define_docs(&db);
    db.put("docs", b"child1", b"quixotic balloon ride").unwrap();
    db.put("docs", b"child2", b"another balloon story").unwrap();
}

#[test]
fn second_process_hits_visible_after_catch_up() {
    let dir = temp_dir("mp");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"parent", b"parent balloon note").unwrap();

    let exe = std::env::current_exe().expect("current exe");
    let status = Command::new(exe)
        .arg("--exact")
        .arg("fts_child_entry")
        .arg("--nocapture")
        .env("PCX2_FTS_ROLE", "write")
        .env("PCX2_FTS_DIR", &dir)
        .status()
        .expect("spawn child");
    assert!(status.success(), "child failed: {status}");

    // Parent handle predates the child's writes; search catches up.
    let hits = db
        .search_text("docs", "balloon", FtsMode::Or, None, 10)
        .unwrap();
    let keys = hit_keys(&hits);
    assert!(keys.contains(&b"child1".to_vec()), "{hits:?}");
    assert!(keys.contains(&b"child2".to_vec()), "{hits:?}");
    assert!(keys.contains(&b"parent".to_vec()), "{hits:?}");
    cleanup(&dir);
}

#[test]
fn bulk_deletes_on_common_term_keep_results() {
    let dir = temp_dir("bulkdel");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    // 240 docs share the common term; delete most of them (posting
    // lists compact repeatedly), then revive a few.
    for i in 0..240u64 {
        db.put(
            "docs",
            format!("d{i:03}").as_bytes(),
            format!("common topic number {i}").as_bytes(),
        )
        .unwrap();
    }
    for i in (0..240u64).filter(|i| i % 3 != 0) {
        db.delete("docs", format!("d{i:03}").as_bytes()).unwrap();
    }
    for i in [1u64, 4, 7] {
        db.put(
            "docs",
            format!("d{i:03}").as_bytes(),
            format!("common revived {i}").as_bytes(),
        )
        .unwrap();
    }
    let hits = db
        .search_text("docs", "common", FtsMode::Or, None, 1000)
        .unwrap();
    let mut keys = hit_keys(&hits);
    keys.sort();
    let expected: Vec<Vec<u8>> = (0..240u64)
        .filter(|i| i % 3 == 0 || [1, 4, 7].contains(i))
        .map(|i| format!("d{i:03}").into_bytes())
        .collect();
    assert_eq!(keys, expected);
    cleanup(&dir);
}

#[test]
fn term_prefix_expands_last_term() {
    let dir = temp_dir("prefix");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"d1", b"the config file".as_ref()).unwrap();
    db.put("docs", b"d2", b"configure the server".as_ref())
        .unwrap();
    db.put("docs", b"d3", b"unrelated words".as_ref()).unwrap();
    db.put("docs", b"d4", b"my configuration".as_ref()).unwrap();

    // Exact "conf" matches nothing (no such dictionary term).
    let hits = db
        .search_text("docs", "conf", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hits.is_empty(), "{hits:?}");

    // Prefix expansion finds config/configure/configuration.
    let hits = db
        .search_text_term_prefix("docs", "conf", FtsMode::Or, None, 10, 32)
        .unwrap();
    let mut keys = hit_keys(&hits);
    keys.sort();
    assert_eq!(keys, vec![b"d1".to_vec(), b"d2".to_vec(), b"d4".to_vec()]);

    // AND: the exact term plus the prefix group (d4 lacks "the").
    let hits = db
        .search_text_term_prefix("docs", "the conf", FtsMode::And, None, 10, 32)
        .unwrap();
    let mut keys = hit_keys(&hits);
    keys.sort();
    assert_eq!(keys, vec![b"d1".to_vec(), b"d2".to_vec()]);

    // AND with an unmatched prefix group is empty.
    let hits = db
        .search_text_term_prefix("docs", "the zzz", FtsMode::And, None, 10, 32)
        .unwrap();
    assert!(hits.is_empty(), "{hits:?}");
    cleanup(&dir);
}

#[test]
fn term_prefix_folding() {
    let dir = temp_dir("prefix-fold");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"street", "Die Straße ist lang".as_bytes())
        .unwrap();
    db.put("docs", b"other", b"plain text here").unwrap();

    // "straße" folds to "strasse"; the query prefix "stra" is
    // folded the same way and range-matches it.
    for query in ["stra", "stras", "strasse"] {
        let hits = db
            .search_text_term_prefix("docs", query, FtsMode::Or, None, 10, 32)
            .unwrap();
        assert_eq!(hit_keys(&hits), vec![b"street".to_vec()], "{query}");
    }
    // Exact search for the bare prefix still finds nothing.
    let hits = db
        .search_text("docs", "stra", FtsMode::Or, None, 10)
        .unwrap();
    assert!(hits.is_empty(), "{hits:?}");
    cleanup(&dir);
}

#[test]
fn term_prefix_expansion_cap() {
    let dir = temp_dir("prefix-cap");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"c1", b"confetti party").unwrap();
    db.put("docs", b"c2", b"config file").unwrap();
    db.put("docs", b"c3", b"configure server").unwrap();
    // Dictionary order for prefix "conf": confetti < config < configure.
    let hits = db
        .search_text_term_prefix("docs", "conf", FtsMode::Or, None, 10, 1)
        .unwrap();
    assert_eq!(hit_keys(&hits), vec![b"c1".to_vec()]);
    let hits = db
        .search_text_term_prefix("docs", "conf", FtsMode::Or, None, 10, 2)
        .unwrap();
    let mut keys = hit_keys(&hits);
    keys.sort();
    assert_eq!(keys, vec![b"c1".to_vec(), b"c2".to_vec()]);
    // Cap 0 means exact-only, and "conf" is not a dictionary term.
    let hits = db
        .search_text_term_prefix("docs", "conf", FtsMode::Or, None, 10, 0)
        .unwrap();
    assert!(hits.is_empty(), "{hits:?}");
    // Cap 0 with the full term behaves like exact search.
    let exact = db
        .search_text("docs", "config", FtsMode::Or, None, 10)
        .unwrap();
    let capped = db
        .search_text_term_prefix("docs", "config", FtsMode::Or, None, 10, 0)
        .unwrap();
    assert_eq!(capped, exact);
    cleanup(&dir);
}

#[test]
fn term_prefix_or_matches_expanded_exact_query() {
    let dir = temp_dir("prefix-or");
    let db = Db::open(&dir, Options::default()).unwrap();
    define_docs(&db);
    db.put("docs", b"d1", b"alpha alpine mountains").unwrap();
    db.put("docs", b"d2", b"alpha only here").unwrap();
    db.put("docs", b"d3", b"alpine only here").unwrap();
    db.put("docs", b"d4", b"nothing relevant").unwrap();
    let expanded = db
        .search_text_term_prefix("docs", "alp", FtsMode::Or, None, 10, 32)
        .unwrap();
    let exact = db
        .search_text("docs", "alpha alpine", FtsMode::Or, None, 10)
        .unwrap();
    assert_eq!(expanded, exact);
    cleanup(&dir);
}
