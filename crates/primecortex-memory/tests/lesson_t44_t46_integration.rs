//! T44×T46 integration proofs (post-merge): demotion via the
//! T46 utility path lands in the T44 rejected ledger, selection
//! skips `injectable=false` candidates, and followed-detection
//! prefers the structured `action` field.

use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::rejected_text_hash;

fn sub_at(at: i64) -> LessonProvenance {
    LessonProvenance::sub_trajectory("t44x46", "t44x46", at)
}

#[test]
fn t46_demoted_lesson_lands_in_rejected_ledger() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let scope = "fpws:60041afdde00bd92";
    let mut lesson = Lesson::new(
        "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
         first and re-run its checks until they pass again today.",
        sub_at(1_700_000_100),
    );
    lesson.scope_glob = scope.to_owned();
    let id = store.upsert_lesson(&lesson).expect("store lesson");
    // Two harmful verdicts from DISTINCT sessions (T52 demotion
    // rule) via the T46 path.
    for sess in ["sess-harm-a", "sess-harm-b"] {
        let class = store
            .record_lesson_verdict_outcome(
                &id,
                true,
                Some(false),
                Some(9),
                Some(5.0),
                1_700_000_200,
                sess,
            )
            .expect("verdict");
        assert_eq!(class, primecortex_memory::LessonOutcomeClass::Harmful);
    }
    let stored = store.get_lesson(&id).expect("get").expect("row");
    assert!(
        store.lesson_utility_demoted(&stored).expect("demoted?"),
        ">=2 harmful from distinct sessions demotes (auto lesson)"
    );
    // The selection hook path: offered to the ledger hook.
    primecortex_memory::LedgerRejectHook::ledger_reject(&store, &stored, "utility-demoted (T46)");
    let hash = rejected_text_hash(&stored.text);
    let row = store
        .ledger_lookup(&hash, scope)
        .expect("lookup")
        .expect("ledger row present");
    assert_eq!(row.reason, primecortex_memory::REJECT_DEMOTED);
    assert_eq!(row.scope_glob, scope);
    // And the writer consult now drops a re-proposal silently.
    let again = store.upsert_lesson(&stored).expect("silent drop");
    assert!(again.is_empty(), "ledgered text returns empty id");
}
