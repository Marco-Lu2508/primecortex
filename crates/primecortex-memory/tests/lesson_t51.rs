//! T51 red/green proofs at the store boundary: candidates never
//! enter the rejected ledger and merge by recurrence; ordinary
//! words never become `<value from the task>` slots; an untyped
//! slot refuses into the ledger; harm needs a baseline built
//! from sessions WITHOUT the lesson; one session never counts a
//! lesson helpful AND harmful.

use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::{LessonUtility, generalise_lesson_text, rejected_text_hash};

fn sub_at(at: i64) -> LessonProvenance {
    LessonProvenance::sub_trajectory("t51", "t51", at)
}

const WEB_LESSON: &str = "When exploring this site takes many steps, follow Shop: \
    follow Shop \u{2192} 'Catalogue' \u{2192} 'Archive' (path `shop-2019.html`) directly \
    instead of browsing broadly first.";

#[test]
fn candidate_reproposal_merges_and_promotes_by_recurrence() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let scope = "fpweb:cb375712083e7196:6814d59dc0cde833";
    let mut first = Lesson::new(
        WEB_LESSON,
        LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_100),
    );
    first.scope_glob = scope.to_owned();
    first.injectable = false;
    first.structure.situation = "exploring this site takes many steps".to_owned();
    first.structure.action = "follow Shop".to_owned();
    let id1 = store.upsert_lesson(&first).expect("candidate stores");
    assert!(!id1.is_empty());
    // T51 cause 1: a candidate is NOT a rejection — no ledger row.
    let hash = rejected_text_hash(WEB_LESSON);
    assert!(
        store.ledger_lookup(&hash, scope).expect("lookup").is_none(),
        "candidate must not enter the rejected ledger"
    );
    assert_eq!(store.all_rejected_lessons().expect("ledger").len(), 0);

    // Re-proposal from a second session: merges into the SAME row
    // (no duplicate) and promotes to injectable by recurrence.
    let mut second = Lesson::new(
        WEB_LESSON,
        LessonProvenance::sub_trajectory("s2", "s2", 1_700_000_200),
    );
    second.scope_glob = scope.to_owned();
    second.injectable = false;
    second.id = id1.clone();
    second.structure = first.structure.clone();
    second
        .structure
        .add_contrast(primecortex_memory::CONTRAST_RECURRENCE);
    second.injectable = true;
    let id2 = store.upsert_lesson(&second).expect("recurrence upsert");
    assert_eq!(id2, id1, "same row merged, no duplicate");
    assert_eq!(store.count_lessons().expect("count"), 1);
    let stored = store.get_lesson(&id1).expect("get").expect("row");
    assert!(stored.injectable, "recurrence promotes");
    assert!(
        stored
            .structure
            .contrast
            .iter()
            .any(|c| c == primecortex_memory::CONTRAST_RECURRENCE),
        "contrast kinds: {:?}",
        stored.structure.contrast
    );
    assert!(
        store
            .lessons_for_fingerprint(scope)
            .expect("fp")
            .iter()
            .any(|l| l.id == id1),
        "promoted lesson now served"
    );
}

#[test]
fn ordinary_words_never_become_value_slots() {
    // Cause 3 real shapes: situation prose words slotted whole.
    let cases: &[(&str, &str)] = &[
        (
            "When exploring this site takes many steps, go directly to `ci/test.sh` instead of browsing broadly first.",
            "explore this workspace and run the tests please",
        ),
        (
            "When the verification `./ci/test.sh --fast` fails, fix the cause first and re-run `./ci/test.sh --fast` until it passes.",
            "run ./ci/test.sh --fast here",
        ),
        (
            "When `./tool` fails, retry it with changed arguments instead of repeating the failing form.",
            "./tool fails here",
        ),
    ];
    for (text, prompt) in cases {
        let out = generalise_lesson_text(text, prompt);
        assert!(
            !out.contains("<value from the task>"),
            "ordinary words must not slot:\n in:  {text}\n out: {out}"
        );
        assert!(!out.contains("<value>"), "raw placeholder: {out}");
    }
    // Typed slots still work: years and flag values.
    let typed = generalise_lesson_text(
        "When exploring this site, follow the path `shop-2022.html` for the 2022 prices.",
        "price in shop-2022.html?",
    );
    assert!(
        typed.contains("<year from the task>"),
        "typed year slot: {typed}"
    );
    let flagged = generalise_lesson_text(
        "When `./tool` fails, retry with --id 42 instead of repeating the failing form.",
        "run ./tool for record 42",
    );
    assert!(
        flagged.contains("--id <id from the task>"),
        "flag slot: {flagged}"
    );
}

#[test]
fn untyped_slot_lesson_refuses_into_ledger() {
    // A lesson whose text WOULD carry an untyped slot (built by a
    // writer that still slots) refuses at the store gate with a
    // ledger row — never stored.
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let bad = "When exploring <value from the task> site takes many steps, go \
               directly to `ci/test.sh` instead of browsing broadly first.";
    let mut lesson = Lesson::new(bad, sub_at(1_700_000_300));
    lesson.scope_glob = "fpws:60041afdde00bd92".to_owned();
    let err = store
        .upsert_lesson(&lesson)
        .expect_err("untyped slot refuses");
    assert!(err.to_string().contains("refused"), "{err}");
    assert_eq!(store.count_lessons().expect("count"), 0, "nothing stored");
    let rows = store.all_rejected_lessons().expect("ledger");
    assert_eq!(rows.len(), 1, "refusal ledgered: {rows:?}");
    assert_eq!(rows[0].reason, primecortex_memory::REJECT_QUALITY);
    assert!(
        rows[0].detail.contains("value"),
        "detail: {}",
        rows[0].detail
    );
}

#[test]
fn harm_needs_baseline_without_the_lesson() {
    // Cause 4: classify pure-function behaviour. Followed+passed
    // with steps over 1.5x a baseline is harmful ONLY when the
    // baseline is meaningful (built from >=2 sessions without the
    // lesson); the store-level baseline path is covered by the
    // verdict-path tests in core. Here: a None baseline (no
    // comparable sessions) must classify Neutral, never Harmful.
    let no_base = primecortex_memory::classify_outcome(true, Some(true), Some(9), None);
    assert_eq!(
        no_base,
        primecortex_memory::LessonOutcomeClass::Neutral,
        "no baseline: neutral, not harmful"
    );
    let with_base = primecortex_memory::classify_outcome(true, Some(true), Some(9), Some(5.0));
    assert_eq!(
        with_base,
        primecortex_memory::LessonOutcomeClass::Harmful,
        "9 steps vs baseline 5 (1.8x): harmful with a real baseline"
    );
    let cheap = primecortex_memory::classify_outcome(true, Some(true), Some(4), Some(5.0));
    assert_eq!(cheap, primecortex_memory::LessonOutcomeClass::Helpful);
}

#[test]
fn one_session_never_counts_helpful_and_harmful() {
    // The in-turn mirror (record_injection_outcome) and the verdict
    // mirror (record_lesson_verdict_outcome) must not both fire
    // helpful+harmful for the same lesson+session. The store
    // records whatever the caller passes; the invariant lives in
    // the attribution path — asserted here at the classify level:
    // a single outcome class per call (already true) AND the
    // lesson counters move by at most one bucket per record.
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let mut lesson = Lesson::new(
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests can import helper here today.",
        LessonProvenance::agent_reported("s1", "s1", 1_700_000_400),
    );
    lesson.scope_glob = "subj:ci/test.sh".to_owned();
    let id = store.upsert_lesson(&lesson).expect("agent stores");
    // In-turn pass (helpful) then a verdict pass with steps over a
    // weak baseline: after T51 the second may add NEITHER harmful
    // (no baseline) — counters show helpful=1, harmful=0.
    store
        .record_injection_outcome(&id, true, primecortex_memory::InjectionOutcome::Passed)
        .expect("in-turn");
    let _ = LessonUtility::default();
    store
        .record_lesson_verdict_outcome(&id, true, Some(true), Some(9), None, 1_700_000_401, "s1")
        .expect("verdict");
    let stored = store.get_lesson(&id).expect("get").expect("row");
    assert_eq!(stored.helpful, 1, "helpful once: {stored:?}");
    assert_eq!(
        stored.harmful, 0,
        "never harmful+helpful same session: {stored:?}"
    );
}
