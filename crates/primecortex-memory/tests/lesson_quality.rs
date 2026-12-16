//! T35 lesson-quality proofs at the store boundary: raw tool
//! output and tool-name chains must be refused by the shared
//! validator on every non-force write, and agent-reported
//! lessons must rank above auto-templated ones for the same
//! structure scope.

use primecortex_memory::lessons::{InjectionOutcome, Lesson, LessonProvenance, LessonTrigger};

const CI_AGENT_LESSON: &str = "When running this project's tests, use ./ci/test.sh --fast \
    (not plain python3 -m unittest), because ci/test.sh sets \
    PYTHONPATH=\".:tools\" so tests can import helper from tools/.";

fn sub_provenance(at: i64) -> LessonProvenance {
    LessonProvenance::sub_trajectory("t35-test", "t35-test", at)
}

#[test]
fn raw_tool_output_lesson_is_refused() {
    // Exact text stored by the sub-trajectory writer in the T32
    // acceptance stores (scope `app/**`, trigger on_failure).
    let raw = "fs.edit app/textutil.py \u{2192} ok: \
               {\"bytes\":111,\"path\":\"app/textutil.py\",\"replacements\":1}";
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let mut lesson = Lesson::new(raw, sub_provenance(1_700_000_100));
    lesson.scope_glob = "app/**".to_owned();
    lesson.trigger = LessonTrigger::OnFailure;
    let err = store
        .upsert_lesson(&lesson)
        .expect_err("raw tool output must be refused");
    assert!(
        err.to_string().contains("refused"),
        "refusal names the gate: {err}"
    );
    assert_eq!(store.count_lessons().expect("count"), 0, "nothing stored");
}

#[test]
fn tool_name_chain_lesson_is_refused() {
    let chain = "When exploring this workspace takes many steps, follow the short \
                 path `browser.cua -> fs.write -> fs.read` directly instead of \
                 browsing broadly first.";
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let lesson = Lesson::new(chain, sub_provenance(1_700_000_100));
    assert!(
        store.upsert_lesson(&lesson).is_err(),
        "tool-name chain must be refused"
    );
    assert_eq!(store.count_lessons().expect("count"), 0, "nothing stored");
}

#[test]
fn agent_reported_ranks_first_for_same_fingerprint() {
    let scope = "fpws:60041afdde00bd92";
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");

    // Two auto-templated lessons, already injected 3 times each
    // (neutral outcomes) so the old injections tie-break wins.
    for (i, text) in [
        "When exploring this workspace takes many steps, follow the short path \
         to `crates/foo/widget.rs` directly instead of browsing broadly first.",
        "When `crates/foo/widget.rs` checks fail, fix the cause first and \
         re-run `cargo test` for `crates/foo/widget.rs` until it passes.",
    ]
    .iter()
    .enumerate()
    {
        let mut auto = Lesson::new(*text, sub_provenance(1_700_000_200 + i as i64));
        auto.scope_glob = scope.to_owned();
        let id = store.upsert_lesson(&auto).expect("auto lesson");
        for _ in 0..3 {
            store
                .record_injection_outcome(&id, false, InjectionOutcome::Unknown)
                .expect("record");
        }
    }

    let mut agent = Lesson::new(
        CI_AGENT_LESSON,
        LessonProvenance::agent_reported("t35-agent", "t35-agent", 1_700_000_000),
    );
    agent.scope_glob = scope.to_owned();
    let agent_id = store.upsert_lesson(&agent).expect("agent lesson");

    let ranked = store.lessons_for_fingerprint(scope).expect("ranked");
    assert_eq!(ranked.len(), 3, "all three lessons: {ranked:?}");
    assert_eq!(
        ranked[0].id,
        agent_id,
        "agent-reported lesson must rank first: {:?}",
        ranked.iter().map(|l| &l.id).collect::<Vec<_>>()
    );
}
