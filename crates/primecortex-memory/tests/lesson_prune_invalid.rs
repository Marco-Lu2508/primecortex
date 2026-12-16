// T35 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T35 follow-up: `prune_invalid_lessons` deletes exactly the
//! stored lessons that fail the shared validator (seeded here
//! with `force`, as pre-T35 stores hold them).

use primecortex_memory::lessons::{Lesson, LessonProvenance};

fn seed(store: &primecortex_memory::MemoryStore, text: &str, force: bool) -> String {
    let mut lesson = Lesson::new(
        text,
        LessonProvenance::verified("pre-t35", "pre-t35", 1_600_000_000),
    );
    lesson.force = force;
    store.upsert_lesson(&lesson).expect("seed")
}

#[test]
fn prune_invalid_removes_exactly_the_junk_lessons() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let raw_id = seed(
        &store,
        "fs.edit app/textutil.py \u{2192} ok: \
         {\"bytes\":111,\"path\":\"app/textutil.py\",\"replacements\":1}",
        true,
    );
    let chain_id = seed(
        &store,
        "When exploring this workspace takes many steps, follow the short \
         path `fs.edit -> shell.run -> memory.add` directly instead of \
         browsing broadly first.",
        true,
    );
    let valid_id = seed(
        &store,
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests can import helper from tools/.",
        false,
    );
    assert_eq!(store.count_lessons().expect("count"), 3);

    let removed = store.prune_invalid_lessons().expect("prune");
    let removed_ids: Vec<&str> = removed.iter().map(|l| l.id.as_str()).collect();
    assert_eq!(
        removed.len(),
        2,
        "exactly the two junk lessons: {removed_ids:?}"
    );
    assert!(removed_ids.contains(&raw_id.as_str()), "{removed_ids:?}");
    assert!(removed_ids.contains(&chain_id.as_str()), "{removed_ids:?}");
    assert!(!removed_ids.contains(&valid_id.as_str()), "{removed_ids:?}");

    assert_eq!(
        store.count_lessons().expect("count"),
        1,
        "valid lesson remains"
    );
    let remaining = store.all_lessons().expect("remaining");
    assert_eq!(remaining[0].id, valid_id);
    assert!(
        store.prune_invalid_lessons().expect("again").is_empty(),
        "second prune is a no-op"
    );
}
