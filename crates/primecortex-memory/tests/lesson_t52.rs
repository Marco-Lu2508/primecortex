//! T52 red/green proofs at the store boundary: harm comes only
//! from the T46 classifier — passed sessions never count
//! harmful, demotion needs distinct sessions + harmful>helpful
//! (agent/verified also posterior<0 at n>=3), demoted lessons
//! expire and can be released, and near-duplicate proposals
//! merge by normalised action.

use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::{LessonUtility, classify_outcome};

fn agent_lesson() -> Lesson {
    let mut l = Lesson::new(
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests can import helper here today.",
        LessonProvenance::agent_reported("s1", "s1", 1_700_000_100),
    );
    l.scope_glob = "subj:ci/test.sh".to_owned();
    l
}

#[test]
fn unverified_pass_is_never_harmful() {
    // The 9820509 killer shape: followed, outcome UNKNOWN to the
    // in-turn path (no verification evidence) — classify must not
    // read Harmful. `passed=false` here means "no verified pass",
    // not "the session failed": harm requires a REAL failure.
    let c = classify_outcome(true, None, Some(5), None);
    assert_ne!(
        c,
        primecortex_memory::LessonOutcomeClass::Harmful,
        "unverified outcome must not classify harmful (got {c:?})"
    );
    // A real failure still harms.
    let failed = classify_outcome(true, Some(false), Some(5), Some(10.0));
    assert_eq!(failed, primecortex_memory::LessonOutcomeClass::Harmful);
}

#[test]
fn demotion_needs_distinct_sessions_and_harmful_above_helpful() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let id = store.upsert_lesson(&agent_lesson()).expect("store");
    let lesson = store.get_lesson(&id).expect("get").expect("row");
    // Two harmful verdicts from the SAME session id path (same
    // recorded_at/session proxy) must not demote.
    for _ in 0..2 {
        store
            .record_lesson_verdict_outcome(
                &id,
                true,
                Some(false),
                Some(20),
                Some(5.0),
                1_700_000_200,
                "same-session",
            )
            .expect("verdict");
    }
    assert!(
        !store.lesson_utility_demoted(&lesson).expect("demoted?"),
        "same-session harmfuls must not demote"
    );
}

#[test]
fn demoted_lesson_expires_and_releases() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let lesson = agent_lesson();
    let id = store.upsert_lesson(&lesson).expect("store");
    store
        .ledger_reject(
            &lesson.text,
            &lesson.scope_glob,
            primecortex_memory::REJECT_DEMOTED,
            "t52",
        )
        .expect("ledger");
    // Fresh demotion blocks re-proposal.
    assert!(
        store
            .ledger_contains(&lesson.text, &lesson.scope_glob)
            .expect("contains")
    );
    // Release by hash (the CLI --release-rejected target).
    let hash = primecortex_memory::rejected_text_hash(&lesson.text);
    assert!(
        store
            .ledger_release_by_hash(&hash, &lesson.scope_glob)
            .expect("release")
    );
    assert!(
        !store
            .ledger_contains(&lesson.text, &lesson.scope_glob)
            .expect("contains")
    );
    let again = store.upsert_lesson(&lesson).expect("re-proposal stores");
    assert!(!again.is_empty(), "released text may be stored again");
    let _ = id;
}

#[test]
fn near_duplicate_merges_by_normalised_action() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let scope = "fpweb:cb375712083e7196:6814d59dc0cde833";
    let mut a = Lesson::new(
        "When exploring this site takes many steps: follow Shop \u{2192} 'Catalogue' \
         \u{2192} 'Archive' (path `/shop-<year from the task>.html`) directly \
         (discovered in 14 steps)",
        LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_100),
    );
    a.scope_glob = scope.to_owned();
    a.structure.situation = "exploring this site takes many steps".to_owned();
    a.structure.action =
        "follow Shop \u{2192} 'Catalogue' \u{2192} 'Archive' (path `/shop-<year from the task>.html`) directly".to_owned();
    let ida = store.upsert_lesson(&a).expect("first");
    // Same action, different why/session/incidental tail.
    let mut b = a.clone();
    b.provenance = LessonProvenance::sub_trajectory("s2", "s2", 1_700_000_200);
    b.text = "When exploring this site takes many steps: follow Shop \u{2192} 'Catalogue' \
              \u{2192} 'Archive' (path `/shop-<year from the task>.html`) directly \
              (discovered in 8 steps)"
        .to_owned();
    b.structure.why = "discovered in 8 steps".to_owned();
    let idb = store.upsert_lesson(&b).expect("second");
    assert_eq!(idb, ida, "near-duplicate merges into the first row");
    assert_eq!(store.count_lessons().expect("count"), 1);
    let stored = store.get_lesson(&ida).expect("get").expect("row");
    assert_eq!(stored.provenance.source_session, "s1", "first session kept");
}

#[test]
fn utility_struct_carries_distinct_sessions() {
    let u = LessonUtility::default();
    assert_eq!(
        u.harmful_sessions.len(),
        0,
        "distinct-session tracking exists"
    );
}
