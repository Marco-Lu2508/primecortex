//! T44 core proofs: contrast gating (candidate vs injectable),
//! recurrence promotion, ledger consults in the writers, and the
//! structured rendering of discovered lessons on the web path
//! (the archive turn the T42 suite scripts).

use super::super::discovered_structure::{contrast_for, structure_for};
use super::*;
use primecortex_types::Message;

fn archive_history() -> Vec<Message> {
    super::web_tests::archive_history_for_t44()
}

#[tokio::test]
async fn auto_lesson_without_contrast_stores_as_candidate() {
    // The archive turn with a CHEAP signal (no recovery, no p50):
    // the Exploration fact has no contrast of its own, so the
    // lesson must store as candidate — listed, never injected.
    let full = archive_history();
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = TurnStructure::at_turn_start(
        "/tmp/ws",
        &format!("look {}", super::web_tests::INDEX_FOR_T44),
    );
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 3,
        ..Default::default()
    };
    let written = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t44-cheap",
        "/tmp/ws",
        &structure,
        &full,
        &signal,
    )
    .await;
    assert_eq!(written, 1, "lesson stored (as candidate)");
    let guard = store.lock().expect("lock");
    let lessons = guard.all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1);
    assert!(
        !lessons[0].injectable,
        "no contrast -> candidate: {lessons:?}"
    );
    assert!(
        guard.candidate_lessons().expect("cands").len() == 1,
        "listed as candidate"
    );
    assert!(
        guard
            .lessons_for_fingerprint(&lessons[0].scope_glob)
            .expect("fp")
            .is_empty(),
        "candidate never served"
    );
    // Evidence rows ride the store with the lesson.
    assert!(
        !guard
            .lesson_evidence(&lessons[0].id)
            .expect("ev")
            .is_empty(),
        "evidence rows appended"
    );
}

#[tokio::test]
async fn costly_turn_promotes_exploration_to_injectable() {
    // Same turn, steps over the p50: family (b) contrast — the
    // shortcut path in a costly trajectory.
    let full = archive_history();
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = TurnStructure::at_turn_start(
        "/tmp/ws",
        &format!("look {}", super::web_tests::INDEX_FOR_T44),
    );
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 40,
        task_p50_steps: Some(8),
        ..Default::default()
    };
    let written = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t44-costly",
        "/tmp/ws",
        &structure,
        &full,
        &signal,
    )
    .await;
    assert_eq!(written, 1);
    let lessons = store.lock().expect("lock").all_lessons().expect("lessons");
    assert!(
        lessons[0].injectable,
        "costly shortcut is contrast: {lessons:?}"
    );
    assert!(
        lessons[0]
            .structure
            .contrast
            .iter()
            .any(|c| c == primecortex_memory::CONTRAST_COSTLY_SHORTCUT),
        "contrast kinds: {:?}",
        lessons[0].structure.contrast
    );
}

#[test]
fn contrast_for_failed_retry_is_in_turn_recovery() {
    let facts = DiscoveredFacts {
        kind: DiscoveredKind::FailedRetry,
        tool: "shell.run".to_owned(),
        program: "./tool".to_owned(),
        shape: "./tool --format=json".to_owned(),
        subject: "tool".to_owned(),
        fail_class: "non-zero exit".to_owned(),
    };
    let signal = crate::reflect::TurnSignal::default();
    let contrast = contrast_for(&facts, &signal);
    assert!(
        contrast.in_turn_recovery,
        "fail->changed-retry is contrast (a)"
    );
    let structure = structure_for(&facts, "sess", &[Message::user("hi")], contrast, 5);
    assert_eq!(structure.situation, "`./tool` fails (non-zero exit)");
    assert!(
        structure.action.contains("--format=json"),
        "action: {}",
        structure.action
    );
    assert!(
        structure.why.contains("recovered in-turn"),
        "why: {}",
        structure.why
    );
}
