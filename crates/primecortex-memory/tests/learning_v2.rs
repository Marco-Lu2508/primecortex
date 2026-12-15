//! Wave 4 learning v2 store-gate proofs (public API only).
//!
//! These two tests are the old-code regression proofs for the
//! specificity write gate and quarantine: they compile against the
//! pre-Wave-4 `lessons.rs` (only `upsert_lesson` / `record_injection`
//! / retrieval existed) and FAIL there — the generic lesson was
//! accepted and the harmful lesson kept being retrieved. Verified by
//! stashing `lessons.rs`, running this file red, and restoring.

use primecortex_memory::MemoryStore;
use primecortex_memory::lessons::{Lesson, LessonProvenance, LessonTrigger};
use primecortex_types::PrimeCortexError;

const BASE: i64 = 1_700_000_000;

fn specific(text: &str) -> Lesson {
    Lesson::new(
        format!("{text} `crates/foo/bar.rs`"),
        LessonProvenance::verified("trace-v2", "session-v2", BASE),
    )
}

#[test]
fn write_gate_refuses_generic_lesson_force_exempt() {
    let store = MemoryStore::in_memory().expect("store");
    let generic = Lesson::new(
        "Outcome was success; review the transcript and repeat the successful move carefully.",
        LessonProvenance::verified("trace-v2", "session-v2", BASE),
    );
    let err = store
        .upsert_lesson(&generic)
        .expect_err("generic lesson must be refused by the write gate");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "expected InvalidInput, got {err:?}"
    );
    let mut forced = generic.clone();
    forced.force = true;
    assert!(
        store.upsert_lesson(&forced).is_ok(),
        "force lessons stay exempt"
    );
    assert!(
        store
            .upsert_lesson(&specific("concrete fix in the widget module"))
            .is_ok(),
        "specific lesson passes"
    );
}

#[test]
fn quarantine_excludes_first_harmful_from_retrieval() {
    let store = MemoryStore::in_memory().expect("store");
    let mut victim = specific("quarantine victim advice");
    victim.trigger = LessonTrigger::OnFailure;
    victim.error_signature = Some("disk full while writing cache file".into());
    let victim_id = store.upsert_lesson(&victim).expect("insert");
    assert!(
        store
            .lessons_for_error("disk full while writing cache file")
            .expect("error query")
            .iter()
            .any(|l| l.id == victim_id),
        "retrievable before harm"
    );
    store
        .record_injection(&victim_id, true, false)
        .expect("first verified harmful");
    assert!(
        store
            .lessons_for_error("disk full while writing cache file")
            .expect("error query")
            .iter()
            .all(|l| l.id != victim_id),
        "quarantined lesson must leave error retrieval"
    );
    assert!(
        store
            .lessons_for_scope("anything.rs")
            .expect("scope")
            .iter()
            .all(|l| l.id != victim_id),
        "quarantined lesson must leave scope retrieval"
    );
}
