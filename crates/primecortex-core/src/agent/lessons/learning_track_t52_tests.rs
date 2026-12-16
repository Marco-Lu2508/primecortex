//! T52 end-to-end guard: six scripted ci-like instances through
//! the real attribution paths. The agent CI lesson is followed
//! and steps FALL; it must stay helpful>=2 / harmful=0, never
//! demote or ledger, and only one row per normalised action
//! may exist at the end. Red against 4c28b62.

use super::super::discovered_structure::turn_ordinal;
use super::super::inject::RenderedLesson;
use super::super::subtraj::attribute_rendered_lessons;
use primecortex_types::Message;

fn ci_history() -> Vec<Message> {
    // fail (plain unittest) -> retry with the fast script -> pass,
    // written shapes mirror the bench ci-test-command family.
    use super::tests::{answer, call, result, shell_fail, shell_ok};
    let mut h = vec![Message::user(
        "Run this project's tests and make them pass please today",
    )];
    h.push(call(
        "c1",
        "shell.run",
        serde_json::json!({ "command": "python3 -m unittest discover -s tests" }),
    ));
    h.push(result(
        "c1",
        "shell.run",
        shell_fail("python3 -m unittest discover -s tests"),
        true,
    ));
    h.push(call(
        "c2",
        "shell.run",
        serde_json::json!({ "command": "./ci/test.sh --fast" }),
    ));
    h.push(result(
        "c2",
        "shell.run",
        shell_ok("./ci/test.sh --fast"),
        false,
    ));
    h.push(answer("All tests pass via ./ci/test.sh --fast."));
    h
}

#[tokio::test]
async fn six_instances_ci_lesson_never_harmful() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    // Instance 1: agent writes the CI lesson via memory.add shape
    // (agent_reported provenance — the bench's best lesson).
    let mut lesson = primecortex_memory::Lesson::new(
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests can import helper here today.",
        primecortex_memory::LessonProvenance::agent_reported("ci-1", "ci-1", 1_700_000_100),
    );
    lesson.scope_glob = "subj:ci/test.sh".to_owned();
    let lesson_id = {
        let guard = store.lock().expect("lock");
        guard.upsert_lesson(&lesson).expect("agent lesson stores")
    };
    assert!(!lesson_id.is_empty());

    // Instance 1 verdict (no lesson rendered, 9 steps) seeds the
    // without-lesson baseline the later verdicts compare against
    // (the bench accumulates exactly this from instance 1).
    {
        let guard = store.lock().expect("lock");
        guard
            .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                session_id: "ci-1".to_owned(),
                passed: Some(true),
                steps: Some(9),
                rendered_lesson_ids: Vec::new(),
                feedback: None,
                judged_outcome: None,
                recorded_at: 1_700_000_150,
            })
            .expect("baseline verdict");
        guard
            .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                session_id: "ci-1b".to_owned(),
                passed: Some(true),
                steps: Some(11),
                rendered_lesson_ids: Vec::new(),
                feedback: None,
                judged_outcome: None,
                recorded_at: 1_700_000_160,
            })
            .expect("baseline verdict 2");
    }

    // Instances 2..6: lesson rendered, followed via the fast
    // script, steps fall (8,7,6,6,5). In-turn attribution runs
    // with NO verification evidence (as on the bench: the check
    // is the lesson's own command, mutation order varies) and
    // the external verdict passes against the seeded baseline
    // (median 10 -> helpful while steps <= 10).
    let steps_seq = [8i64, 7, 6, 6, 5];
    for (idx, steps) in steps_seq.iter().enumerate() {
        let session = format!("ci-{}", idx + 2);
        let history = ci_history();
        let _ord = turn_ordinal(&history);

        let rendered = vec![RenderedLesson {
            id: lesson_id.clone(),
            text: lesson.text.clone(),
            action: "use ./ci/test.sh --fast".to_owned(),
            exclude: Vec::new(),
            sent_at_call: Some(0),
        }];
        let call_log = vec![
            "shell.run {\"command\":\"python3 -m unittest discover -s tests\"}".to_owned(),
            "shell.run {\"command\":\"./ci/test.sh --fast\"}".to_owned(),
        ];
        let signal = crate::reflect::TurnSignal {
            finished_cleanly: true,
            steps: *steps as usize,
            ..Default::default()
        };
        attribute_rendered_lessons(
            Some(&store),
            crate::agent::LessonStoreMode::ReadWrite,
            &rendered,
            &call_log,
            &signal,
        );
        // External verdict: passed, falling steps, baseline =
        // median of the seeded without-lesson verdicts (10).
        {
            let guard = store.lock().expect("lock");
            let baseline = guard
                .scope_baseline_before(&lesson_id, 1_700_000_400)
                .expect("baseline");
            guard
                .record_lesson_verdict_outcome(
                    &lesson_id,
                    true,
                    Some(true),
                    Some(*steps),
                    baseline,
                    1_700_000_200 + idx as i64,
                    &session,
                )
                .expect("verdict");
        }
    }

    let guard = store.lock().expect("lock");
    let stored = guard.get_lesson(&lesson_id).expect("get").expect("row");
    assert_eq!(
        stored.harmful, 0,
        "harmful stays 0 through 6 instances: {stored:?}"
    );
    assert!(stored.helpful >= 2, "helpful accumulates: {stored:?}");
    assert!(
        !guard.lesson_utility_demoted(&stored).expect("demoted?"),
        "never demoted"
    );
    // One row per normalised action: the agent lesson is the only
    // CI row (no near-duplicate clones accumulated).
    let ci_rows = guard
        .all_lessons()
        .expect("all")
        .iter()
        .filter(|l| l.text.contains("ci/test.sh"))
        .count();
    assert_eq!(ci_rows, 1, "exactly one CI lesson row");
    assert_eq!(
        guard.all_rejected_lessons().expect("ledger").len(),
        0,
        "never ledgered"
    );
}
