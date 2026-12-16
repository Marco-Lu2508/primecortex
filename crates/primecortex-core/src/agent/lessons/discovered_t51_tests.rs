//! T51 core proofs: the archive-like turn (long exploration,
//! short direct route) is injectable via the in-turn shortcut
//! contrast; candidate re-proposals merge by recurrence and
//! never touch the rejected ledger; verdict attribution never
//! marks a passed lesson harmful without a real baseline.

use super::super::discovered_structure::contrast_for;
use super::*;
use primecortex_types::Message;

fn archive_history() -> Vec<Message> {
    super::web_tests::archive_history_for_t44()
}

fn web_structure() -> TurnStructure {
    TurnStructure::at_turn_start(
        "/tmp/ws",
        &format!("look {}", super::web_tests::INDEX_FOR_T44),
    )
}

#[test]
fn exploration_shortcut_contrast_from_own_cost() {
    // Cause 2: a first-discovery exploration fact (8+ tool steps
    // taken, direct route is one fetch down the chain) carries
    // in-turn contrast even with NO p50 baseline at all.
    let facts = DiscoveredFacts {
        kind: DiscoveredKind::Exploration,
        tool: "browser.open".to_owned(),
        program: String::new(),
        shape: "Shop \u{2192} 'Catalogue' \u{2192} 'Archive' @ /shop-2019.html".to_owned(),
        subject: String::new(),
        fail_class: String::new(),
    };
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 11,
        task_p50_steps: None,
        ..Default::default()
    };
    let contrast = contrast_for(&facts, &signal);
    assert!(
        contrast.costly_shortcut,
        "exploration cost 11 vs direct route 1 fetch: shortcut contrast (got {contrast:?})"
    );
    // A short turn with no baseline is NOT contrast.
    let cheap = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 2,
        task_p50_steps: None,
        ..Default::default()
    };
    assert!(
        !contrast_for(&facts, &cheap).costly_shortcut,
        "2 steps vs 1-fetch route: no excess cost"
    );
}

#[tokio::test]
async fn archive_turn_stores_injectable_via_shortcut_contrast() {
    // Cause 2 end-to-end at the writer: the scripted archive turn
    // (11 steps, no p50) stores INJECTABLE, not candidate.
    let full = archive_history();
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = web_structure();
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 11,
        ..Default::default()
    };
    let written = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t51-archive-1",
        "/tmp/ws",
        &structure,
        &full,
        &signal,
    )
    .await;
    assert_eq!(written, 1, "one lesson written");
    let guard = store.lock().expect("lock");
    let lessons = guard.all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1);
    assert!(
        lessons[0].injectable,
        "shortcut contrast makes it injectable: {lessons:?}"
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
    // Cause 1: no candidate ledger rows for injectable lessons,
    // and (below) none for candidates either.
    assert_eq!(
        guard.all_rejected_lessons().expect("ledger").len(),
        0,
        "no ledger rows from the archive write"
    );
}

#[tokio::test]
async fn candidate_reproposal_merges_without_ledger() {
    // Cause 1 at the writer: a cheap exploration turn stores a
    // candidate; the SAME proposal from a second session merges
    // into that row (no duplicate, no ledger row) and promotes.
    let full = archive_history();
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = web_structure();
    let cheap = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 2,
        ..Default::default()
    };
    let w1 = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t51-rec-1",
        "/tmp/ws",
        &structure,
        &full,
        &cheap,
    )
    .await;
    assert_eq!(w1, 1);
    {
        let guard = store.lock().expect("lock");
        let lessons = guard.all_lessons().expect("lessons");
        assert_eq!(lessons.len(), 1);
        assert!(!lessons[0].injectable, "first sighting: candidate");
        assert_eq!(
            guard.all_rejected_lessons().expect("ledger").len(),
            0,
            "candidate writes no ledger row"
        );
    }
    // Second session, same turn shape: merges + promotes.
    let w2 = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t51-rec-2",
        "/tmp/ws",
        &structure,
        &full,
        &cheap,
    )
    .await;
    assert_eq!(w2, 1, "second proposal merges");
    let guard = store.lock().expect("lock");
    let lessons = guard.all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1, "merged, no duplicate: {lessons:?}");
    assert!(lessons[0].injectable, "recurrence promotes");
    assert!(
        lessons[0]
            .structure
            .contrast
            .iter()
            .any(|c| c == primecortex_memory::CONTRAST_RECURRENCE),
        "recurrence recorded: {:?}",
        lessons[0].structure.contrast
    );
    assert_eq!(
        guard.all_rejected_lessons().expect("ledger").len(),
        0,
        "still no ledger rows"
    );
}
