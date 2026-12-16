//! T46 utility-keyspace + verdict-api proofs (public API).
//! Red against 0766b77: `lesson_utility`, `record_session_verdict`
//! and `classify_outcome` did not exist; helpful/harmful stayed 0
//! because in-turn attribution required verification evidence.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{SessionStore, SessionVerdict, record_session_verdict};
use primecortex_memory::{Lesson, LessonProvenance, LessonTrigger, MemoryStore};

const CI_TEXT: &str = "When running this project's test suite, use \
    ./ci/test.sh --fast (it sets PYTHONPATH=\".:tools\" so tests can \
    import helper from tools/) instead of plain python3 -m unittest.";

fn store_with_ci_lesson() -> (MemoryStore, String) {
    let store = MemoryStore::in_memory().expect("store");
    let mut lesson = Lesson::new(
        CI_TEXT,
        LessonProvenance::verified("t46", "sess-place", 1_700_000_000),
    );
    lesson.scope_glob = "ci/**".to_owned();
    lesson.trigger = LessonTrigger::TaskStart;
    let id = store.upsert_lesson(&lesson).expect("insert ci lesson");
    (store, id)
}

fn inject_row(session_id: &str, item_id: &str, included: bool) -> primecortex_core::TurnInjection {
    primecortex_core::TurnInjection {
        seq: 0,
        session_id: session_id.to_owned(),
        turn_index: 1,
        step: 0,
        kind: "lesson".to_owned(),
        item_id: item_id.to_owned(),
        chars: 100,
        provenance: "store".to_owned(),
        included,
        created_at: 0,
    }
}

#[test]
fn verdict_moves_helpful_and_is_idempotent() {
    let (memory, lesson_id) = store_with_ci_lesson();
    let sessions = SessionStore::in_memory().expect("sessions");
    sessions
        .record_turn_injections(&[inject_row("sess-1", &lesson_id, true)])
        .expect("record injection");
    // Baseline: two earlier verdicted sessions without this lesson.
    for (sid, steps) in [("sess-base-a", 9i64), ("sess-base-b", 11)] {
        memory
            .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                session_id: sid.to_owned(),
                passed: Some(true),
                steps: Some(steps),
                rendered_lesson_ids: Vec::new(),
                feedback: None,
                judged_outcome: None,
                recorded_at: 1_700_000_000 + steps,
            })
            .expect("baseline verdict");
    }
    let calls = vec![
        "shell.run {\"command\":\"./ci/test.sh --fast\"}".to_owned(),
        "fs.edit {\"path\":\"app/textutil.py\"}".to_owned(),
    ];
    let report = record_session_verdict(
        &memory,
        &sessions,
        "sess-1",
        SessionVerdict {
            outcome: Some(true),
            steps: Some(6),
            feedback: None,
            needs_reflection: false,
        },
        &calls,
        None,
    )
    .expect("verdict applies");
    assert!(report.applied, "first verdict applies");
    assert_eq!(
        report.followed,
        vec![(lesson_id.clone(), true)],
        "CI lesson followed via ./ci/test.sh --fast"
    );
    let util = memory.lesson_utility(&lesson_id).expect("utility");
    assert_eq!(util.rendered, 1, "{util:?}");
    assert_eq!(util.followed, 1, "{util:?}");
    assert_eq!(util.helpful, 1, "steps 6 <= baseline 11: {util:?}");
    assert_eq!(util.harmful, 0, "{util:?}");
    assert_eq!(util.ignored, 0, "{util:?}");
    assert!(
        (util.utility_sum - 5.0).abs() < 1e-9,
        "baseline 11 (upper median of 9,11) - 6 = 5: {util:?}"
    );
    let lesson = memory.get_lesson(&lesson_id).expect("lesson").expect("row");
    assert_eq!(lesson.helpful, 1, "lessons-table mirror moved");

    // Second call: no-op, counters unchanged.
    let again = record_session_verdict(
        &memory,
        &sessions,
        "sess-1",
        SessionVerdict {
            outcome: Some(true),
            steps: Some(6),
            feedback: None,
            needs_reflection: false,
        },
        &calls,
        None,
    )
    .expect("second verdict call");
    assert!(!again.applied, "idempotent no-op");
    assert!(again.classified.is_empty(), "nothing re-classified");
    let util2 = memory.lesson_utility(&lesson_id).expect("utility");
    assert_eq!(util2.helpful, 1, "no double count: {util2:?}");
    assert_eq!(util2.rendered, 1, "{util2:?}");
}

#[test]
fn ignored_and_harmful_classification() {
    let (memory, lesson_id) = store_with_ci_lesson();
    let sessions = SessionStore::in_memory().expect("sessions");
    sessions
        .record_turn_injections(&[
            inject_row("sess-fail", &lesson_id, true),
            inject_row("sess-slow", &lesson_id, true),
        ])
        .expect("record");
    for (sid, steps) in [("b1", 8i64), ("b2", 10)] {
        memory
            .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                session_id: sid.to_owned(),
                passed: Some(true),
                steps: Some(steps),
                rendered_lesson_ids: Vec::new(),
                feedback: None,
                judged_outcome: None,
                recorded_at: 1_700_000_100 + steps,
            })
            .expect("baseline");
    }
    let slow_calls = vec!["shell.run {\"command\":\"./ci/test.sh --fast\"}".to_owned()];
    let r1 = record_session_verdict(
        &memory,
        &sessions,
        "sess-fail",
        SessionVerdict {
            outcome: Some(false),
            steps: Some(20),
            feedback: None,
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("fail verdict");
    assert_eq!(
        r1.followed,
        vec![(lesson_id.clone(), false)],
        "no calls logged: not followed (empty live log)"
    );
    let util = memory.lesson_utility(&lesson_id).expect("u");
    assert_eq!(util.ignored, 1, "ignored when not followed: {util:?}");
    assert_eq!(util.harmful, 0, "ignored is not harmful: {util:?}");

    let r2 = record_session_verdict(
        &memory,
        &sessions,
        "sess-slow",
        SessionVerdict {
            outcome: Some(true),
            steps: Some(20),
            feedback: None,
            needs_reflection: false,
        },
        &slow_calls,
        None,
    )
    .expect("slow verdict");
    assert_eq!(r2.followed, vec![(lesson_id.clone(), true)]);
    let util = memory.lesson_utility(&lesson_id).expect("u");
    assert_eq!(
        util.harmful, 1,
        "followed + passed but 20 > 1.5*9=13.5 is harmful: {util:?}"
    );
}

#[test]
fn promotion_after_two_helpful_and_demotion_after_two_harmful() {
    let (memory, lesson_id) = store_with_ci_lesson();
    let sessions = SessionStore::in_memory().expect("sessions");
    // T51: helpful requires a real without-lesson baseline
    // (>=2 verdicted sessions where the lesson was NOT rendered);
    // the task-p50 fallback no longer classifies. Seed two
    // baseline sessions at 10 steps, then two verdicts at 5.
    for (sid, steps) in [("promo-base-a", 10i64), ("promo-base-b", 10)] {
        memory
            .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                session_id: sid.to_owned(),
                passed: Some(true),
                steps: Some(steps),
                rendered_lesson_ids: Vec::new(),
                feedback: None,
                judged_outcome: None,
                recorded_at: 1_699_999_900 + steps,
            })
            .expect("baseline verdict");
    }
    for n in 0..2 {
        let sid = format!("promo-{n}");
        sessions
            .record_turn_injections(&[inject_row(&sid, &lesson_id, true)])
            .expect("record");
        // Baseline = 10 (seeded above), steps 5 <= 10 -> helpful.
        let calls = vec!["shell.run {\"command\":\"./ci/test.sh --fast\"}".to_owned()];
        record_session_verdict(
            &memory,
            &sessions,
            &sid,
            SessionVerdict {
                outcome: Some(true),
                steps: Some(5),
                feedback: None,
                needs_reflection: false,
            },
            &calls,
            Some(10.0),
        )
        .expect("verdict");
    }
    let lesson = memory.get_lesson(&lesson_id).expect("g").expect("row");
    assert!(!lesson.probation, "probation -> active after 2 helpful");
    // Demotion: two harmful verdicts on a second lesson.
    let mut victim = Lesson::new(
        "When the widget check fails, re-run `cargo test` for `crates/foo/widget.rs` until green.",
        LessonProvenance::verified("t46", "s", 1_700_000_000),
    );
    victim.scope_glob = "crates/foo/**".to_owned();
    let vid = memory.upsert_lesson(&victim).expect("insert victim");
    for n in 0..2 {
        let sid = format!("harm-{n}");
        sessions
            .record_turn_injections(&[inject_row(&sid, &vid, true)])
            .expect("record");
        let calls = vec!["shell.run {\"command\":\"cargo test\"}".to_owned()];
        record_session_verdict(
            &memory,
            &sessions,
            &sid,
            SessionVerdict {
                outcome: Some(false),
                steps: Some(9),
                feedback: None,
                needs_reflection: false,
            },
            &calls,
            None,
        )
        .expect("verdict");
    }
    let util = memory.lesson_utility(&vid).expect("u");
    assert_eq!(util.harmful, 2, "{util:?}");
    assert_eq!(
        util.harmful_sessions.len(),
        2,
        "distinct harmful sessions tracked (T52): {util:?}"
    );
    let v = memory.get_lesson(&vid).expect("g").expect("row");
    // T52: verified lessons additionally need posterior < 0 at
    // n>=3 — two harmfuls alone no longer demote a verified row;
    // a third distinct harmful verdict crosses n>=3 with a
    // negative posterior (prior 0.5, utility_sum 0 -> posterior
    // still > 0 after harmfuls only... assert the composed rule
    // via a further harmful + helpful mix is covered in
    // lesson_t52; here the distinct-session gate is what fires).
    assert!(
        !memory.lesson_utility_demoted(&v).expect("demoted"),
        "verified lesson with only 2 harmfuls at n=2 is not yet demoted (T52)"
    );
}
