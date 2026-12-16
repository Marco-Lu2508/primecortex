//! T51 end-to-end learning-track guard (scripted, no browser):
//! three archive-like instances write into ONE store through
//! the real discovered writer; instance >= 2 must find the
//! navigation lesson injectable (retrievable) with no untyped
//! slot; a ci-like fail->retry lesson followed by cheaper
//! passes must never read harmful without a real baseline.
//! Red against 3264747.

use super::*;
use primecortex_types::Message;

fn archive_history() -> Vec<Message> {
    super::web_tests::archive_history_for_t44()
}

#[tokio::test]
async fn three_instances_inject_nav_lesson_without_untyped_slots() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = TurnStructure::at_turn_start(
        "/tmp/ws",
        &format!("look {}", super::web_tests::INDEX_FOR_T44),
    );
    let scope = {
        let guard = store.lock().expect("lock");
        let _ = &guard;
        // Web lessons scope by fpweb probe; take it from a write.
        String::new()
    };
    let _ = scope;
    let mut written_total = 0usize;
    for (idx, session) in ["inst-1", "inst-2", "inst-3"].iter().enumerate() {
        let signal = crate::reflect::TurnSignal {
            finished_cleanly: true,
            steps: 11,
            ..Default::default()
        };
        let written = write_discovered_lessons(
            Some(&store),
            crate::agent::LessonStoreMode::ReadWrite,
            None,
            session,
            "/tmp/ws",
            &structure,
            &archive_history(),
            &signal,
        )
        .await;
        written_total += written;
        if idx >= 1 {
            // Instance >= 2: the family's lesson is served.
            let guard = store.lock().expect("lock");
            let served = guard
                .all_lessons()
                .expect("lessons")
                .iter()
                .filter(|l| l.injectable)
                .count();
            assert!(
                served >= 1,
                "instance {} must have an injectable navigation lesson (written={written_total})",
                idx + 1
            );
        }
    }
    let guard = store.lock().expect("lock");
    let lessons = guard.all_lessons().expect("lessons");
    assert!(!lessons.is_empty(), "lessons written");
    for l in &lessons {
        assert!(
            !l.text.contains("<value from the task>"),
            "untyped slot in stored lesson: {}",
            l.text
        );
        assert!(
            !l.text.contains("<value>"),
            "bare placeholder in stored lesson: {}",
            l.text
        );
    }
    assert!(
        lessons.iter().any(|l| l.injectable),
        "at least one injectable: {lessons:?}"
    );
    assert_eq!(
        guard.all_rejected_lessons().expect("ledger").len(),
        0,
        "candidates never ledgered"
    );
}

#[test]
fn ci_passes_never_harmful_without_baseline() {
    // Cause 4 at the classify/store level: followed+passed with
    // dropping steps and NO baseline (the bench runner passes
    // None) stays helpful-or-neutral, never harmful; and a
    // lesson is never both helpful and harmful from one verdict.
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let mut lesson = primecortex_memory::Lesson::new(
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests can import helper here today.",
        primecortex_memory::LessonProvenance::agent_reported("ci-1", "ci-1", 1_700_000_100),
    );
    lesson.scope_glob = "subj:ci/test.sh".to_owned();
    let id = store.upsert_lesson(&lesson).expect("agent stores");
    // Two following passed verdicts with falling steps, no baseline.
    for steps in [8i64, 6] {
        store
            .record_lesson_verdict_outcome(
                &id,
                true,
                Some(true),
                Some(steps),
                None,
                1_700_000_200,
                "ci-x",
            )
            .expect("verdict");
    }
    let stored = store.get_lesson(&id).expect("get").expect("row");
    assert_eq!(
        stored.harmful, 0,
        "passed+followed never harmful w/o baseline: {stored:?}"
    );
}
