//! LEARN-13 indexed-query tests (see `lessons_index`).

use crate::lessons::{Lesson, LessonProvenance, LessonTrigger};
use crate::store::MemoryStore;
use crate::store::api::{T_LESSONS, entry_key};

fn lesson(text: &str, scope: &str, sig: Option<&str>) -> Lesson {
    let mut l = Lesson::new(
        format!("{text} `crates/foo/bar.rs` does the thing"),
        LessonProvenance::verified("t", "s", 1_700_000_000),
    );
    l.scope_glob = scope.to_owned();
    l.error_signature = sig.map(str::to_owned);
    l.trigger = LessonTrigger::OnFailure;
    l
}

fn corrupt_row(store: &MemoryStore, id: &str) {
    store
        .db_handle()
        .put(T_LESSONS, &entry_key(id), b"not-json-garbage")
        .expect("corrupt put");
}

/// LEARN-13 red/green core: a corrupt UNRELATED lesson row
/// must not break (or be decoded by) scope/error queries or
/// the anti-junk check. Pre-index code load_all-decodes every
/// row and fails all three with a decode error.
#[test]
fn unrelated_corrupt_lesson_is_never_decoded() {
    let store = MemoryStore::in_memory().expect("store");
    let good = store
        .upsert_lesson(&lesson(
            "good scope fix",
            "crates/foo/**",
            Some("alpha beta gamma"),
        ))
        .expect("insert good");
    let bad = store
        .upsert_lesson(&lesson("bad scope fix", "other/**", Some("zeta eta theta")))
        .expect("insert bad");
    corrupt_row(&store, &bad);
    // Scope query over the good scope: candidates only.
    let scoped = store
        .lessons_for_scope("crates/foo/mod.rs")
        .expect("scope query must not decode unrelated row");
    assert!(scoped.iter().any(|l| l.id == good), "good lesson missing");
    // Error query sharing tokens only with the good lesson.
    let by_error = store
        .lessons_for_error("alpha beta gamma epsilon")
        .expect("error query must not decode unrelated row");
    assert!(
        by_error.iter().any(|l| l.id == good),
        "error candidate missing: {by_error:?}"
    );
    // Anti-junk path (empty-id upsert) over a fresh scope.
    let fresh = lesson("fresh scope fix", "newscope/**", None);
    let id = store
        .upsert_lesson(&fresh)
        .expect("antijunk must not decode unrelated row");
    assert!(!id.is_empty());
}

#[test]
fn bucket_assignment_covers_matching_shapes() {
    let store = MemoryStore::in_memory().expect("store");
    let cases: Vec<(&str, &str, bool)> = vec![
        ("crates/foo/**", "crates/foo/bar.rs", true),
        ("crates/foo/**", "other/bar.rs", false),
        ("*.rs", "deep/nested/x.rs", true),
        ("**/*.rs", "deep/nested/x.rs", true),
        ("", "anything/at/all.txt", true),
        ("**", "anything/at/all.txt", true),
        ("c*/bar.rs", "crates/bar.rs", true),
        ("exact.rs", "a/b/exact.rs", true),
    ];
    for (scope, path, want) in &cases {
        let id = store
            .upsert_lesson(&lesson(&format!("shape {scope}"), scope, None))
            .expect("insert");
        let hits = store.lessons_for_scope(path).expect("query");
        assert_eq!(
            hits.iter().any(|l| l.id == id),
            *want,
            "scope {scope:?} vs path {path:?}"
        );
    }
}
