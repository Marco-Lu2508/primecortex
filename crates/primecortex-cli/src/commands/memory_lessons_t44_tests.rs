//! T44 CLI proofs: `--candidates` lists contrast-gated rows,
//! `--rejected` lists the ledger, structure/evidence surface in
//! the main listing, and the flags parse.

use super::memory_lessons_views::{render_candidates_text, render_rejected_text};

fn t44_store() -> primecortex_memory::MemoryStore {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    // Candidate (auto, no contrast).
    let mut candidate = primecortex_memory::Lesson::new(
        "When exploring this workspace takes many steps, go directly to \
         `tools/helper.py`, `./ci/test.sh --fast` instead of browsing broadly first.",
        primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_100),
    );
    candidate.scope_glob = "fpws:60041afdde00bd92".to_owned();
    candidate.injectable = false;
    candidate.structure.situation = "exploring this workspace takes many steps".to_owned();
    candidate.structure.action = "go directly to `tools/helper.py`".to_owned();
    store.upsert_lesson(&candidate).expect("candidate");
    // Ledgered junk refusal.
    store
        .ledger_reject(
            "When `browser.run` fails (tool error), retry it with changed \
             arguments (keys: actions) instead of repeating the failing form.",
            "fpweb:cb375712083e7196:6814d59dc0cde833",
            primecortex_memory::REJECT_JUNK,
            "batch_or_meta_retry",
        )
        .expect("ledger");
    store
}

#[test]
fn candidates_and_rejected_render() {
    let store = t44_store();
    let cands = render_candidates_text(&store, 20).expect("candidates");
    assert!(cands.contains("candidate lessons:"), "{cands}");
    assert!(cands.contains("tools/helper.py"), "{cands}");
    let rejected = render_rejected_text(&store, 20).expect("rejected");
    assert!(rejected.contains("rejected lessons:"), "{rejected}");
    assert!(rejected.contains("reason=junk"), "{rejected}");
    assert!(rejected.contains("batch_or_meta_retry"), "{rejected}");
}

#[test]
fn main_listing_shows_candidate_and_structure() {
    let store = t44_store();
    let text = super::memory_lessons::render_lessons_text(&store, None, 20).expect("render");
    assert!(text.contains("candidate=true"), "{text}");
    assert!(text.contains("[structure]"), "{text}");
}

#[test]
fn candidates_rejected_flags_parse() {
    // Test via the flags module directly (the strict parser used
    // by the bin dispatcher): `parse_flags` sees the whole argv,
    // so feed it a full command line.
    let flags = crate::cli::flags::parse_flags(&[
        "primecortex".to_owned(),
        "memory".to_owned(),
        "lessons".to_owned(),
        "--candidates".to_owned(),
        "--rejected".to_owned(),
    ])
    .expect("parse");
    assert!(flags.cmd.candidates, "candidates flag");
    assert!(flags.cmd.rejected, "rejected flag");
}
