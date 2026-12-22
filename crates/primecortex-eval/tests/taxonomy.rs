// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Opus 2.5 acceptance tests (scoped): deterministic failure
//! taxonomy from synthetic `TurnTraceRecord`s — one episode per
//! class, the documented `loop` vs `success_costly` precedence in
//! both directions, empty input, sparse counts, JSON roundtrip.
//! Fake/local only — pure functions over hand-built records.

use primecortex_eval::taxonomy::{classify_all, classify_all_with_hints, classify_episode};
use primecortex_eval::{
    EpisodeKey, EpisodeOutcomeHint, FailureClass, TaxonomyConfig, ToolTraceFact, TurnTraceRecord,
};
use std::collections::BTreeMap;

fn tool(name: &str, is_error: bool) -> ToolTraceFact {
    ToolTraceFact {
        name: name.to_owned(),
        latency_ms: 1,
        is_error,
        bytes_returned: 10,
        command: String::new(),
        target_path: String::new(),
    }
}

/// One record of session `session`, turn `turn`, at `step`.
fn rec(
    session: &str,
    turn: u64,
    step: u64,
    tools: Vec<ToolTraceFact>,
    finish: &str,
) -> TurnTraceRecord {
    TurnTraceRecord {
        session_id: session.to_owned(),
        turn_index: turn,
        step,
        model: "fake-model".to_owned(),
        input_tokens: Some(1),
        cached_input_tokens: None,
        cache_creation_tokens: None,
        reasoning_tokens: None,
        output_tokens: Some(1),
        model_latency_ms: Some(1),
        tools,
        finish_reason: finish.to_owned(),
        config_hash: String::new(),
        served_provider: String::new(),
        served_model: String::new(),
        reviews: Vec::new(),
    }
}

fn cfg() -> TaxonomyConfig {
    TaxonomyConfig::default()
}

fn hint() -> EpisodeOutcomeHint {
    EpisodeOutcomeHint::default()
}

fn classify_one(records: &[TurnTraceRecord]) -> (FailureClass, String) {
    let episode = classify_episode(records, &hint(), &cfg()).expect("non-empty episode");
    (episode.class, episode.reason)
}

fn episode_with_steps(session: &str, turn: u64, steps: u64, clean: bool) -> Vec<TurnTraceRecord> {
    // fs.read at step 0, then bare steps; last step clean or not.
    (0..steps)
        .map(|step| {
            let tools = if step == 0 {
                vec![tool("fs.read", false)]
            } else {
                Vec::new()
            };
            let finish = if step + 1 == steps && clean {
                "stop"
            } else {
                "tool_calls"
            };
            rec(session, turn, step, tools, finish)
        })
        .collect()
}

#[test]
fn success_cheap_clean_tool_turn() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::SuccessCheap, "{reason}");
}

#[test]
fn success_cheap_text_only_when_hint_verifies() {
    // No tool action would be misread_spec trace-only (below), but a
    // caller-verified text answer is a cheap success.
    let records = vec![rec("s", 0, 0, vec![], "stop")];
    let verified = EpisodeOutcomeHint {
        verified_success: Some(true),
        ..hint()
    };
    let episode = classify_episode(&records, &verified, &cfg()).expect("episode");
    assert_eq!(
        episode.class,
        FailureClass::SuccessCheap,
        "{}",
        episode.reason
    );
}

#[test]
fn misread_spec_ends_without_tool_action() {
    let records = vec![rec("s", 0, 0, vec![], "stop")];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::MisreadSpec, "{reason}");
    assert!(reason.contains("no tool action"), "{reason}");
}

#[test]
fn gave_up_quiet_stop_hint_beats_misread_spec() {
    let records = vec![rec("s", 0, 0, vec![], "stop")];
    let quiet = EpisodeOutcomeHint {
        quiet_stop: Some(true),
        ..hint()
    };
    let episode = classify_episode(&records, &quiet, &cfg()).expect("episode");
    assert_eq!(episode.class, FailureClass::GaveUp, "{}", episode.reason);
}

#[test]
fn gave_up_steps_exhausted_hint() {
    let records = episode_with_steps("s", 0, 3, false);
    let exhausted = EpisodeOutcomeHint {
        steps_exhausted: Some(true),
        ..hint()
    };
    let episode = classify_episode(&records, &exhausted, &cfg()).expect("episode");
    assert_eq!(episode.class, FailureClass::GaveUp, "{}", episode.reason);
}

#[test]
fn gave_up_trace_only_non_clean_trailing_off() {
    // Tools ran, no error at the end, but no clean stop and no
    // verifier signal: the episode trailed off.
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.read", false)], "tool_calls"),
        rec("s", 0, 1, vec![tool("fs.grep", false)], ""),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::GaveUp, "{reason}");
}

#[test]
fn wrong_file_hint_out_of_scope_target() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
    ];
    let scoped = EpisodeOutcomeHint {
        out_of_scope_targets: vec!["docs/other.md".to_owned()],
        ..hint()
    };
    let episode = classify_episode(&records, &scoped, &cfg()).expect("episode");
    assert_eq!(episode.class, FailureClass::WrongFile, "{}", episode.reason);
    assert!(
        episode.reason.contains("docs/other.md"),
        "{}",
        episode.reason
    );
}

#[test]
fn wrong_file_trace_first_write_error() {
    // Trace approximation: failed fs.write as the very first
    // dispatch, even though the episode later stops cleanly.
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.write", true)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::WrongFile, "{reason}");
    assert!(reason.contains("first tool dispatch"), "{reason}");
    // A failed *read* first is not wrong_file (recovered read error
    // on a clean finish prices as costly, pc12-style).
    let read_first = vec![
        rec("s", 0, 0, vec![tool("fs.read", true)], "tool_calls"),
        rec("s", 0, 1, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 2, vec![], "stop"),
    ];
    let (class, _) = classify_one(&read_first);
    assert_eq!(class, FailureClass::SuccessCostly);
}

#[test]
fn loop_hint_loop_guard_stopped() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.read", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
    ];
    let guarded = EpisodeOutcomeHint {
        loop_guard_stopped: Some(true),
        ..hint()
    };
    let episode = classify_episode(&records, &guarded, &cfg()).expect("episode");
    assert_eq!(episode.class, FailureClass::Loop, "{}", episode.reason);
}

#[test]
fn loop_trace_repeat_threshold_without_clean_finish() {
    let records: Vec<TurnTraceRecord> = (0..5)
        .map(|step| rec("s", 0, step, vec![tool("fs.read", false)], "tool_calls"))
        .collect();
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::Loop, "{reason}");
    assert!(reason.contains(">= loop threshold"), "{reason}");
}

#[test]
fn tool_error_unrecovered_final_dispatch_errors() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.read", false)], "tool_calls"),
        rec("s", 0, 1, vec![tool("shell.run", true)], "tool_calls"),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::ToolErrorUnrecovered, "{reason}");
}

#[test]
fn success_costly_recovered_tool_error() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.read", true)], "tool_calls"),
        rec("s", 0, 1, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 2, vec![], "stop"),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::SuccessCostly, "{reason}");
    assert!(reason.contains("recovered tool error"), "{reason}");
}

#[test]
fn success_costly_steps_over_pc12_fallback_floor() {
    // COSTLY_SUCCESS_FALLBACK_MIN_STEPS = 15 (core pc12 constant).
    let records = episode_with_steps("s", 0, 15, true);
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::SuccessCostly, "{reason}");
    assert!(reason.contains("costly fallback"), "{reason}");
    // 14 steps stay cheap under the same rule.
    let (class, _) = classify_one(&episode_with_steps("s", 0, 14, true));
    assert_eq!(class, FailureClass::SuccessCheap);
}

#[test]
fn success_costly_p50_hint_strictly_over() {
    let records = episode_with_steps("s", 0, 6, true);
    let over = EpisodeOutcomeHint {
        verified_success: Some(true),
        task_p50_steps: Some(5),
        ..hint()
    };
    let episode = classify_episode(&records, &over, &cfg()).expect("episode");
    assert_eq!(
        episode.class,
        FailureClass::SuccessCostly,
        "{}",
        episode.reason
    );
    // Exactly at the p50 is not over it (pc12 strict comparison).
    let at = EpisodeOutcomeHint {
        task_p50_steps: Some(6),
        ..over
    };
    let episode = classify_episode(&records, &at, &cfg()).expect("episode");
    assert_eq!(
        episode.class,
        FailureClass::SuccessCheap,
        "{}",
        episode.reason
    );
}

/// Documented precedence, clean direction: a repeat run at the
/// loop threshold (>=15 steps too) that finishes cleanly is
/// `success_costly`, mirroring pc12 (loop-guard nudge + clean
/// finish = costly success, guard abort = failure).
#[test]
fn precedence_clean_loop_run_is_success_costly_not_loop() {
    let mut records: Vec<TurnTraceRecord> = (0..5)
        .map(|step| rec("s", 0, step, vec![tool("fs.read", false)], "tool_calls"))
        .collect();
    for step in 5..15 {
        let finish = if step == 14 { "stop" } else { "tool_calls" };
        records.push(rec("s", 0, step, vec![], finish));
    }
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::SuccessCostly, "{reason}");
    assert!(reason.contains("loop threshold"), "{reason}");
}

/// Documented precedence, dirty direction: the same long,
/// repeat-heavy episode without a clean finish is `loop` — the
/// loop signal wins over the costly-step signal.
#[test]
fn precedence_dirty_loop_run_is_loop_not_success_costly() {
    let mut records: Vec<TurnTraceRecord> = (0..5)
        .map(|step| rec("s", 0, step, vec![tool("fs.read", false)], "tool_calls"))
        .collect();
    for step in 5..15 {
        records.push(rec("s", 0, step, vec![], "tool_calls"));
    }
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::Loop, "{reason}");
}

#[test]
fn flaky_verify_across_episodes_same_session() {
    let mut records = vec![
        rec("s", 0, 0, vec![tool("shell.run", true)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
        rec("s", 1, 0, vec![tool("shell.run", false)], "tool_calls"),
        rec("s", 1, 1, vec![], "stop"),
        // Different session: its shell.run failure is not flaky
        // (no success elsewhere in *that* session) — it ends on the
        // error without recovery instead.
        rec("other", 0, 0, vec![tool("shell.run", true)], "tool_calls"),
    ];
    let report = classify_all(&records, &cfg());
    let by_key: BTreeMap<EpisodeKey, FailureClass> = report
        .episodes
        .iter()
        .map(|e| (EpisodeKey::new(&e.session_id, e.turn_index), e.class))
        .collect();
    assert_eq!(
        by_key[&EpisodeKey::new("s", 0)],
        FailureClass::FlakyVerify,
        "{report:?}"
    );
    assert_eq!(by_key[&EpisodeKey::new("s", 1)], FailureClass::SuccessCheap);
    assert_eq!(
        by_key[&EpisodeKey::new("other", 0)],
        FailureClass::ToolErrorUnrecovered
    );
    // Shuffled input order must not change the report.
    records.reverse();
    let shuffled = classify_all(&records, &cfg());
    assert_eq!(shuffled, report);
}

#[test]
fn flaky_verify_within_episode_mixed_outcome() {
    let records = vec![
        rec("s", 0, 0, vec![tool("shell.run", true)], "tool_calls"),
        rec("s", 0, 1, vec![tool("shell.run", false)], "tool_calls"),
        rec("s", 0, 2, vec![], "stop"),
    ];
    let (class, reason) = classify_one(&records);
    assert_eq!(class, FailureClass::FlakyVerify, "{reason}");
}

#[test]
fn empty_input_empty_report() {
    let report = classify_all(&[], &cfg());
    assert!(report.episodes.is_empty());
    assert!(
        report.counts.is_empty(),
        "empty input = empty counts: {report:?}"
    );
    assert_eq!(report.total_episodes(), 0);
    assert_eq!(report.count(FailureClass::Loop), 0);
    assert_eq!(classify_episode(&[], &hint(), &cfg()), None);
}

#[test]
fn counts_are_sparse_and_sum_to_episodes() {
    let mut records = vec![
        rec("a", 0, 0, vec![tool("fs.write", false)], "tool_calls"),
        rec("a", 0, 1, vec![], "stop"),
        rec("b", 0, 0, vec![], "stop"),
    ];
    records.extend(episode_with_steps("c", 0, 15, true));
    let report = classify_all(&records, &cfg());
    assert_eq!(report.total_episodes(), 3);
    assert_eq!(report.count(FailureClass::SuccessCheap), 1);
    assert_eq!(report.count(FailureClass::MisreadSpec), 1);
    assert_eq!(report.count(FailureClass::SuccessCostly), 1);
    assert_eq!(
        report.count(FailureClass::Loop),
        0,
        "missing class counts as 0"
    );
    let summed: usize = report.counts.values().sum();
    assert_eq!(summed, 3);
    // Deterministic episode order: (session_id, turn_index).
    let keys: Vec<(&str, u64)> = report
        .episodes
        .iter()
        .map(|e| (e.session_id.as_str(), e.turn_index))
        .collect();
    assert_eq!(keys, vec![("a", 0), ("b", 0), ("c", 0)]);
    // Record references point back at the source steps.
    let costly = &report.episodes[2];
    assert_eq!(
        (costly.first_step, costly.last_step, costly.step_count),
        (0, 14, 15)
    );
}

#[test]
fn hints_keyed_by_episode_in_classify_all_with_hints() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.read", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
        rec("s", 1, 0, vec![], "stop"),
    ];
    let mut hints: BTreeMap<EpisodeKey, EpisodeOutcomeHint> = BTreeMap::new();
    hints.insert(
        EpisodeKey::new("s", 0),
        EpisodeOutcomeHint {
            loop_guard_stopped: Some(true),
            ..hint()
        },
    );
    hints.insert(
        EpisodeKey::new("s", 1),
        EpisodeOutcomeHint {
            quiet_stop: Some(true),
            ..hint()
        },
    );
    let report = classify_all_with_hints(&records, &hints, &cfg());
    assert_eq!(report.episodes[0].class, FailureClass::Loop);
    assert_eq!(report.episodes[1].class, FailureClass::GaveUp);
}

#[test]
fn verifier_failure_clean_finish_is_residual_misread_spec() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
    ];
    let failed = EpisodeOutcomeHint {
        verified_success: Some(false),
        ..hint()
    };
    let episode = classify_episode(&records, &failed, &cfg()).expect("episode");
    assert_eq!(
        episode.class,
        FailureClass::MisreadSpec,
        "{}",
        episode.reason
    );
    assert!(episode.reason.contains("residual"), "{}", episode.reason);
}

#[test]
fn report_json_roundtrip() {
    let records = vec![
        rec("s", 0, 0, vec![tool("fs.write", false)], "tool_calls"),
        rec("s", 0, 1, vec![], "stop"),
        rec("s", 1, 0, vec![], "stop"),
    ];
    let report = classify_all(&records, &cfg());
    let json = serde_json::to_string(&report).expect("report serializes");
    // Stable snake_case class names on the wire.
    assert!(json.contains("\"success_cheap\""), "{json}");
    assert!(json.contains("\"misread_spec\""), "{json}");
    let parsed: primecortex_eval::TaxonomyReport =
        serde_json::from_str(&json).expect("own JSON parses");
    assert_eq!(parsed, report);
    // Empty report roundtrips too.
    let empty = classify_all(&[], &cfg());
    let parsed_empty: primecortex_eval::TaxonomyReport =
        serde_json::from_str(&serde_json::to_string(&empty).expect("empty serializes"))
            .expect("empty parses");
    assert_eq!(parsed_empty, empty);
}
