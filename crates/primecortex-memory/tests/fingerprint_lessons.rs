// T32 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T32 store-level proofs: fingerprint-scoped retrieval across two
//! temp dirs, normalized-text dedupe, the per-scope cap, and
//! agent-reported provenance (public API only).

use primecortex_memory::fingerprint::{web_path_probe, web_scope, workspace_scope};
use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::{MAX_LESSONS_PER_SCOPE, MemoryStore};

const BASE: i64 = 1_700_000_000;

fn lesson(text: &str, scope: &str) -> Lesson {
    let mut lesson = Lesson::new(text, LessonProvenance::verified("t32", "s1", BASE));
    lesson.scope_glob = scope.to_owned();
    lesson
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir =
        std::env::temp_dir().join(format!("pc-t32-store-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn fingerprint_lesson_served_in_same_structure_dir_only() {
    // Two temp dirs, same top-level structure → same fingerprint:
    // the lesson written under dir A's scope is retrieved with
    // dir B's probe. A different structure is not served.
    let a = temp_dir("a");
    let b = temp_dir("b");
    for dir in [&a, &b] {
        std::fs::write(dir.join("seed.txt"), "").expect("seed");
        std::fs::write(dir.join("prompt.txt"), "").expect("prompt");
    }
    let scope_a = workspace_scope(&a).expect("fp a");
    let scope_b = workspace_scope(&b).expect("fp b");
    assert_eq!(scope_a, scope_b);

    let store = MemoryStore::in_memory().expect("store");
    store
        .upsert_lesson(&lesson(
            "When `python3 -m json.tool` rejects input, retry with the `--compact` flag form",
            &scope_a,
        ))
        .expect("write fp lesson");
    let hits = store.lessons_for_fingerprint(&scope_b).expect("query");
    assert_eq!(hits.len(), 1, "same-structure dir must be served");

    std::fs::write(b.join("extra-entry.txt"), "").expect("extra");
    let scope_b2 = workspace_scope(&b).expect("fp b2");
    assert_ne!(scope_a, scope_b2);
    let hits = store.lessons_for_fingerprint(&scope_b2).expect("query2");
    assert!(hits.is_empty(), "different structure must not be served");
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn web_fingerprint_probe_ignores_port() {
    let store = MemoryStore::in_memory().expect("store");
    let scope = web_scope("http://127.0.0.1:8912/items/42", "Order Board");
    store
        .upsert_lesson(&lesson(
            "When opening the order board page, use `browser.open` on the items path directly",
            &scope,
        ))
        .expect("write web lesson");
    // Turn-start probe: different host+port, same path pattern.
    let probe = web_path_probe("http://localhost:7001/items/99");
    let hits = store.lessons_for_fingerprint(&probe).expect("query");
    assert_eq!(hits.len(), 1, "port change must still serve");
    let other = web_path_probe("http://localhost:7001/cart/99");
    assert!(
        store
            .lessons_for_fingerprint(&other)
            .expect("query2")
            .is_empty(),
        "different path pattern must not serve"
    );
}

#[test]
fn dedupe_by_normalized_text_and_scope() {
    let store = MemoryStore::in_memory().expect("store");
    let first = store
        .upsert_lesson(&lesson(
            "When running the checker, pass `--fast` to `ci/test.sh` for speed",
            "ci/**",
        ))
        .expect("first");
    // Same normalized text + scope, fresh candidate → same id, no row.
    let second = store
        .upsert_lesson(&lesson(
            "when  running the checker, pass `--fast` to `ci/test.sh` for speed",
            "ci/**",
        ))
        .expect("second");
    assert_eq!(first, second, "duplicate must resolve to the stored id");
    assert_eq!(store.count_lessons().expect("count"), 1);
    // Same text under a different scope is a different lesson.
    let third = store
        .upsert_lesson(&lesson(
            "When running the checker, pass `--fast` to `ci/test.sh` for speed",
            "other/**",
        ))
        .expect("third");
    assert_ne!(first, third);
    assert_eq!(store.count_lessons().expect("count"), 2);
}

#[test]
fn per_scope_cap_refuses_beyond_limit() {
    let store = MemoryStore::in_memory().expect("store");
    for i in 0..MAX_LESSONS_PER_SCOPE {
        store
            .upsert_lesson(&lesson(
                &format!("When case {i} appears, run `tool-{i} --mode fast` now please"),
                "cap/**",
            ))
            .unwrap_or_else(|e| panic!("insert {i}: {e}"));
    }
    let err = store
        .upsert_lesson(&lesson(
            "When one more case appears, run `tool-overflow --mode fast` now",
            "cap/**",
        ))
        .expect_err("overflow insert must be refused");
    assert!(
        err.to_string().contains("per-scope cap"),
        "cap error must name the rule: {err}"
    );
    assert_eq!(store.count_lessons().expect("count"), MAX_LESSONS_PER_SCOPE);
}

#[test]
fn agent_reported_provenance_admitted_and_quarantined_on_verified_failure() {
    let store = MemoryStore::in_memory().expect("store");
    let mut lesson = Lesson::new(
        "When the deploy script stalls, pass `--timeout 30` to `deploy.sh` directly",
        LessonProvenance::agent_reported("t32", "s-agent", BASE),
    );
    assert!(!lesson.provenance.verified_outcome);
    lesson.scope_glob = "fpws:0123456789abcdef".to_owned();
    let id = store.upsert_lesson(&lesson).expect("agent lesson stored");
    // Verified harmful attribution quarantines agent-reported too.
    let updated = store.record_injection(&id, true, false).expect("record");
    assert!(updated.quarantined, "agent lesson must quarantine");
    assert!(
        store
            .lessons_for_fingerprint("fpws:0123456789abcdef")
            .expect("query")
            .is_empty(),
        "quarantined lesson must not be retrieved"
    );
}
