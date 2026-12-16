// T37 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T37 lesson-hygiene proofs at the store boundary: garbled
//! command items, meta-tool subjects and output-only path
//! lessons (the exact texts from the T35 live stores) must be
//! refused by the shared validator on non-force writes and
//! removed by `prune_invalid_lessons` from pre-gate stores.

use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::lessons_quality::validate_lesson_text;

const GARBLED_WORDS: &str = "When exploring this workspace takes many steps, go directly \
    to `words.txt`, `sort ---;`, `answer.txt`, `cat ---; --format=json` instead of \
    browsing broadly first.";
const GARBLED_TOOL: &str = "When exploring this workspace takes many steps, go directly \
    to `cities.csv`, `./tool; --format`, `answer.txt`, `cat --format=json` instead of \
    browsing broadly first.";
const META_TOOL: &str = "When `memory.add` fails (tool error), retry it with changed \
    arguments (keys: text) instead of repeating the failing form.";
const OUTPUT_ONLY: &str = "When exploring this workspace takes many steps, follow the \
    short path `answer.txt` directly instead of browsing broadly first.";
const VALID_AGENT: &str = "When running workspace ./tool for cities.csv, plain ./tool \
    exits 2; use ./tool --format=json to emit machine-readable JSON with city and \
    population.";
const VALID_PATH: &str = "When exploring this workspace takes many steps, go directly \
    to `cities.csv`, `./tool --format=json` instead of browsing broadly first.";

fn seed_force(store: &primecortex_memory::MemoryStore, text: &str) -> String {
    let mut lesson = Lesson::new(
        text,
        LessonProvenance::verified("pre-t37", "pre-t37", 1_600_000_000),
    );
    lesson.force = true;
    store.upsert_lesson(&lesson).expect("seed")
}

#[test]
fn validator_rejects_garbled_command_items() {
    for text in [GARBLED_WORDS, GARBLED_TOOL] {
        let verdict = validate_lesson_text(text);
        assert!(
            !verdict.passed,
            "garbled command list must fail: {text} -> {verdict:?}"
        );
        assert_eq!(verdict.reason, "garbled_command_item", "reason for: {text}");
    }
}

#[test]
fn validator_rejects_meta_tool_subject() {
    let verdict = validate_lesson_text(META_TOOL);
    assert!(!verdict.passed, "meta-tool lesson must fail: {verdict:?}");
    assert_eq!(verdict.reason, "meta_tool_lesson");
}

#[test]
fn validator_rejects_output_only_path_lesson() {
    let verdict = validate_lesson_text(OUTPUT_ONLY);
    assert!(!verdict.passed, "output-only lesson must fail: {verdict:?}");
    assert_eq!(verdict.reason, "output_only_path");
}

#[test]
fn validator_keeps_valid_agent_and_path_lessons() {
    for text in [VALID_AGENT, VALID_PATH] {
        let verdict = validate_lesson_text(text);
        assert!(
            verdict.passed,
            "valid lesson must pass: {text} -> {verdict:?}"
        );
    }
    // Outside path lessons, a backticked code snippet carrying
    // `;` is a convention statement (the eval oracle shape for
    // fam-missing-registration), not a garbled command item.
    let snippet = "A new module file counts only when `src/lib.rs` also declares it \
                   with `pub mod <name>;` in this crate.";
    let verdict = validate_lesson_text(snippet);
    assert!(verdict.passed, "code snippet lesson must pass: {verdict:?}");
}

#[test]
fn non_force_meta_tool_lesson_is_refused_at_write() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let lesson = Lesson::new(
        META_TOOL,
        LessonProvenance::agent_reported("t37", "t37", 1_700_000_000),
    );
    assert!(
        store.upsert_lesson(&lesson).is_err(),
        "meta-tool lesson must be refused on write"
    );
    assert_eq!(store.count_lessons().expect("count"), 0, "nothing stored");
}

#[test]
fn prune_invalid_removes_garbled_meta_and_output_lessons() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let garbled_id = seed_force(&store, GARBLED_WORDS);
    let garbled2_id = seed_force(&store, GARBLED_TOOL);
    let meta_id = seed_force(&store, META_TOOL);
    let output_id = seed_force(&store, OUTPUT_ONLY);
    let mut valid = Lesson::new(
        VALID_AGENT,
        LessonProvenance::agent_reported("t37", "t37", 1_600_000_000),
    );
    valid.scope_glob = "fpws:ef6c8e2bda1ce768".to_owned();
    let valid_id = store.upsert_lesson(&valid).expect("valid seed");
    assert_eq!(store.count_lessons().expect("count"), 5);

    let removed = store.prune_invalid_lessons().expect("prune");
    let removed_ids: Vec<&str> = removed.iter().map(|l| l.id.as_str()).collect();
    assert_eq!(
        removed.len(),
        4,
        "all four junk shapes pruned: {removed_ids:?}"
    );
    for junk in [&garbled_id, &garbled2_id, &meta_id, &output_id] {
        assert!(removed_ids.contains(&junk.as_str()), "{removed_ids:?}");
    }
    assert!(!removed_ids.contains(&valid_id.as_str()), "{removed_ids:?}");
    assert_eq!(store.count_lessons().expect("count"), 1, "valid remains");
}
