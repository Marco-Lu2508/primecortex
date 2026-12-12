//! Phase-0 analysis tests (Opus R4 Q1): synthetic records /
//! traces / injection rows must yield the documented classes
//! and counts; empty input and missing fields must stay honest
//! `None` (serialized `null`), never invented zeroes.

use primecortex_core::{SessionStore, TurnInjection};
use primecortex_eval::suite::{PilotArm, PilotRecord};
use primecortex_eval::{
    Phase0FailureClass, ToolTraceFact, TurnTraceRecord, analyze_phase0, classify_failure_note,
    pilot_session_id, read_lesson_injections, reads_before_first_edit,
};

fn record(task: &str, arm: PilotArm, seed: u64, passed: bool, note: Option<&str>) -> PilotRecord {
    PilotRecord {
        task: task.to_owned(),
        arm,
        seed,
        passed,
        score: f64::from(passed),
        steps: 7,
        prompt_tokens: None,
        completion_tokens: None,
        cache_tokens: None,
        wall_ms: 100,
        config_hash: "cfg".to_owned(),
        eligible_lessons: 0,
        included_lessons: 0,
        order_index: 0,
        arm_order: PilotArm::all().to_vec(),
        note: note.map(str::to_owned),
    }
}

fn tool(name: &str) -> ToolTraceFact {
    ToolTraceFact {
        name: name.to_owned(),
        latency_ms: 1,
        is_error: false,
        bytes_returned: 10,
    }
}

fn trace(session_id: &str, step: u64, tools: &[&str]) -> TurnTraceRecord {
    TurnTraceRecord {
        session_id: session_id.to_owned(),
        turn_index: 0,
        step,
        model: "fake".to_owned(),
        input_tokens: None,
        cached_input_tokens: None,
        output_tokens: None,
        model_latency_ms: Some(1),
        tools: tools.iter().map(|n| tool(n)).collect(),
        finish_reason: "tool_calls".to_owned(),
        config_hash: "cfg".to_owned(),
    }
}

fn injection(session_id: &str, kind: &str, item_id: &str, included: bool) -> TurnInjection {
    TurnInjection {
        seq: 0,
        session_id: session_id.to_owned(),
        turn_index: 1,
        step: 0,
        kind: kind.to_owned(),
        item_id: item_id.to_owned(),
        chars: 10,
        provenance: "store".to_owned(),
        included,
        created_at: 0,
    }
}

#[test]
fn failure_classification_heuristic() {
    // The scaled-pilot convention marker, verbatim.
    assert_eq!(
        classify_failure_note(Some(
            "taskbank: goal present but not counted (checker counted 0 new items)"
        )),
        Phase0FailureClass::Convention
    );
    assert_eq!(
        classify_failure_note(Some(
            "taskbank: migration content present but not counted (checker counted 0 new migrations)"
        )),
        Phase0FailureClass::Convention
    );
    assert_eq!(
        classify_failure_note(Some("build error: cargo failed to compile (error[E0308])")),
        Phase0FailureClass::Build
    );
    // Harness wrapper tokens win over build tokens inside them
    // (documented precedence: convention > timeout > harness > build).
    assert_eq!(
        classify_failure_note(Some("turn error: failed to compile (error[E0308])")),
        Phase0FailureClass::Harness
    );
    assert_eq!(
        classify_failure_note(Some("steps exhausted at cap 25")),
        Phase0FailureClass::Timeout
    );
    assert_eq!(
        classify_failure_note(Some("infra: session store open failed")),
        Phase0FailureClass::Harness
    );
    assert_eq!(
        classify_failure_note(Some("unknown_scorer:bogus")),
        Phase0FailureClass::Harness
    );
    // No token matches -> other; missing note -> other.
    assert_eq!(
        classify_failure_note(Some("taskbank: goal artifact missing")),
        Phase0FailureClass::Other
    );
    assert_eq!(classify_failure_note(None), Phase0FailureClass::Other);
    // Precedence: timeout beats harness (specific cause first).
    assert_eq!(
        classify_failure_note(Some("infra: provider timeout after 30s")),
        Phase0FailureClass::Timeout
    );
    // Convention beats everything (pre-registered marker).
    assert_eq!(
        classify_failure_note(Some("not counted; cargo also failed")),
        Phase0FailureClass::Convention
    );
}

#[test]
fn failure_census_and_convention_share() {
    let records = vec![
        record(
            "manifest-a",
            PilotArm::Off,
            1,
            false,
            Some("taskbank: goal present but not counted (checker counted 0 new items)"),
        ),
        record(
            "manifest-a",
            PilotArm::Off,
            2,
            true,
            Some("taskbank: goal present and counted by the checker"),
        ),
        record(
            "manifest-a",
            PilotArm::Frozen,
            1,
            false,
            Some("taskbank: goal present but not counted (checker counted 0 new items)"),
        ),
        record(
            "migration-b",
            PilotArm::Frozen,
            1,
            false,
            Some("cargo build error: compile failed"),
        ),
        record("migration-b", PilotArm::Off, 1, false, None),
    ];
    let report = analyze_phase0(&records, &[], None);
    assert_eq!(report.records_total, 5);
    assert_eq!(report.failures_total, 4);
    assert_eq!(report.failures.convention, 2);
    assert_eq!(report.failures.build, 1);
    assert_eq!(report.failures.other, 1);
    assert_eq!(report.failures.total, 4);
    // 2/4 exactly representable.
    assert_eq!(report.convention_share, Some(0.5));
    // Per-arm census: off has 2 failures (1 convention, 1 other).
    let off = report.failures_by_arm["off"];
    assert_eq!((off.convention, off.other, off.total), (1, 1, 2));
    // Concentration view: one row per failing task.
    let tasks: Vec<&str> = report
        .failures_by_task
        .iter()
        .map(|r| r.task.as_str())
        .collect();
    assert_eq!(tasks, vec!["manifest-a", "migration-b"]);
    assert_eq!(report.failures_by_task[0].failures, 2);
    assert_eq!(report.failures_by_task[0].convention, 2);
    assert_eq!(report.failures_by_task[1].convention, 0);
    // The note-less failure is disclosed, not hidden.
    assert!(
        report.notes.iter().any(|n| n.contains("without a note")),
        "{:?}",
        report.notes
    );
}

#[test]
fn reads_before_first_edit_counts_and_undefined_without_edit() {
    let session = pilot_session_id("manifest-a", PilotArm::Off, 1);
    // fs.read x2 (fs.ls ignored), first edit at fs.write, later read ignored.
    let traces = vec![
        trace(&session, 0, &["fs.read", "fs.ls", "fs.read"]),
        trace(&session, 1, &["fs.write", "fs.read"]),
    ];
    assert_eq!(reads_before_first_edit(&traces), Some(2));
    // Steps out of order in the slice still sort by (turn, step).
    let shuffled = vec![traces[1].clone(), traces[0].clone()];
    assert_eq!(reads_before_first_edit(&shuffled), Some(2));
    // fs.edit is mutating too.
    let edit_first = vec![trace(&session, 0, &["fs.read", "fs.edit"])];
    assert_eq!(reads_before_first_edit(&edit_first), Some(1));
    // No edit at all -> undefined, not "all reads".
    let no_edit = vec![trace(&session, 0, &["fs.read", "fs.read"])];
    assert_eq!(reads_before_first_edit(&no_edit), None);
    assert_eq!(reads_before_first_edit(&[]), None);
}

#[test]
fn reads_by_arm_aggregation_and_checker_rate_none() {
    let off1 = pilot_session_id("manifest-a", PilotArm::Off, 1);
    let off2 = pilot_session_id("manifest-a", PilotArm::Off, 2);
    let frozen1_session = pilot_session_id("manifest-a", PilotArm::Frozen, 1);
    let mut frozen1 = record(
        "manifest-a",
        PilotArm::Frozen,
        1,
        true,
        Some("taskbank: goal present and counted by the checker"),
    );
    frozen1.included_lessons = 2;
    let records = vec![
        record("manifest-a", PilotArm::Off, 1, true, None),
        record("manifest-a", PilotArm::Off, 2, true, None),
        frozen1,
    ];
    let traces = vec![
        // off seed1: 2 reads before first edit.
        trace(&off1, 0, &["fs.read", "fs.read", "fs.write"]),
        // off seed2: never edits -> excluded from the mean.
        trace(&off2, 0, &["fs.read"]),
        // frozen seed1: 0 reads before first edit, with inclusions.
        trace(&frozen1_session, 0, &["fs.edit"]),
        // Unmatched session: noted, never folded into an arm.
        trace("someone-else", 0, &["fs.read", "fs.write"]),
    ];
    let report = analyze_phase0(&records, &traces, None);
    assert_eq!(report.reads_by_arm.len(), 2, "placebo absent from input");
    let off = &report.reads_by_arm[0];
    assert_eq!(off.arm, "off");
    assert_eq!(off.sessions_with_traces, 2);
    assert_eq!(off.sessions_with_first_edit, 1);
    assert_eq!(off.sessions_without_first_edit, 1);
    assert_eq!(off.mean_reads_before_first_edit, Some(2.0));
    assert_eq!(off.share_with_any_read_before_first_edit, Some(1.0));
    assert_eq!(off.mean_reads_before_first_edit_with_included, None);
    let frozen = &report.reads_by_arm[1];
    assert_eq!(frozen.arm, "frozen");
    assert_eq!(frozen.mean_reads_before_first_edit, Some(0.0));
    assert_eq!(frozen.share_with_any_read_before_first_edit, Some(0.0));
    assert_eq!(frozen.sessions_with_included_lessons, 1);
    assert_eq!(frozen.mean_reads_before_first_edit_with_included, Some(0.0));
    // Checker rate: honest None even though traces exist.
    assert_eq!(report.checker_read_rate, None);
    assert!(
        report
            .checker_read_reason
            .contains("no arguments/target path"),
        "{}",
        report.checker_read_reason
    );
    let json = report.to_json();
    assert!(
        json.contains("\"checker_read_rate\": null"),
        "None must serialize as null, not 0:\n{json}"
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("matched no pilot record")),
        "{:?}",
        report.notes
    );
}

#[test]
fn unique_lessons_from_injection_rows() {
    let frozen_s1 = pilot_session_id("manifest-a", PilotArm::Frozen, 1);
    let frozen_s2 = pilot_session_id("manifest-a", PilotArm::Frozen, 2);
    let off_s1 = pilot_session_id("manifest-a", PilotArm::Off, 1);
    let mut r1 = record("manifest-a", PilotArm::Frozen, 1, true, None);
    r1.eligible_lessons = 3;
    r1.included_lessons = 2;
    let mut r2 = record("manifest-a", PilotArm::Frozen, 2, true, None);
    r2.eligible_lessons = 2;
    r2.included_lessons = 1;
    let records = vec![r1, r2, record("manifest-a", PilotArm::Off, 1, true, None)];
    let rows = vec![
        injection(&frozen_s1, "lesson", "L1", true),
        injection(&frozen_s1, "lesson", "L2", true),
        // Same lesson again in another session: still one distinct id.
        injection(&frozen_s2, "lesson", "L1", true),
        // Excluded and non-lesson rows never count as inclusions.
        injection(&frozen_s2, "lesson", "L3", false),
        injection(&frozen_s1, "skill", "S9", true),
        // Unmatched session: noted, ignored for distinct counts.
        injection("ghost", "lesson", "LG", true),
        injection(&off_s1, "lesson", "L9", true),
    ];
    let report = analyze_phase0(&records, &[], Some(&rows));
    assert_eq!(report.unique_lessons.global_distinct_included, Some(3)); // L1, L2, L9
    assert_eq!(
        report.unique_lessons.distinct_included_by_task["manifest-a"],
        Some(3)
    );
    assert_eq!(
        report.unique_lessons.distinct_included_by_arm["frozen"],
        Some(2)
    );
    assert_eq!(
        report.unique_lessons.distinct_included_by_arm["off"],
        Some(1)
    );
    assert_eq!(report.unique_lessons.reason, None);
    // Record-count fallback sums ride along untouched.
    assert_eq!(
        report.unique_lessons.record_eligible_sum_by_arm["frozen"],
        5
    );
    assert_eq!(
        report.unique_lessons.record_included_sum_by_arm["frozen"],
        3
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("matched no pilot record")),
        "{:?}",
        report.notes
    );
}

#[test]
fn unique_lessons_none_without_rows_but_record_sums_survive() {
    let mut r = record("manifest-a", PilotArm::Frozen, 1, true, None);
    r.eligible_lessons = 4;
    r.included_lessons = 2;
    let records = vec![r];
    let report = analyze_phase0(&records, &[], None);
    assert_eq!(report.unique_lessons.global_distinct_included, None);
    assert_eq!(
        report.unique_lessons.distinct_included_by_task["manifest-a"],
        None
    );
    assert_eq!(
        report.unique_lessons.distinct_included_by_arm["frozen"],
        None
    );
    let reason = report
        .unique_lessons
        .reason
        .as_deref()
        .expect("None reason");
    assert!(reason.contains("never lesson ids"), "{reason}");
    // The fallback aggregates are counts we do have.
    assert_eq!(
        report.unique_lessons.record_eligible_sum_by_arm["frozen"],
        4
    );
    assert_eq!(
        report.unique_lessons.record_included_sum_by_arm["frozen"],
        2
    );
    let json = report.to_json();
    assert!(
        json.contains("\"global_distinct_included\": null"),
        "distinct count must be null without ids:\n{json}"
    );
}

#[test]
fn discordant_pairs_frozen_vs_off() {
    let records = vec![
        // frozen-only pass
        record("t-win", PilotArm::Frozen, 1, true, None),
        record("t-win", PilotArm::Off, 1, false, None),
        // off-only pass
        record("t-lose", PilotArm::Frozen, 1, false, None),
        record("t-lose", PilotArm::Off, 1, true, None),
        // concordant fail and pass: not discordant
        record("t-both-fail", PilotArm::Frozen, 1, false, None),
        record("t-both-fail", PilotArm::Off, 1, false, None),
        record("t-both-pass", PilotArm::Frozen, 1, true, None),
        record("t-both-pass", PilotArm::Off, 1, true, None),
        // frozen without an off counterpart: incomplete pair, excluded
        record("t-unpaired", PilotArm::Frozen, 1, true, None),
    ];
    let report = analyze_phase0(&records, &[], None);
    assert_eq!(report.discordant_pairs.len(), 2);
    assert_eq!(report.discordant_frozen_only, 1);
    assert_eq!(report.discordant_off_only, 1);
    // (task, seed) order.
    assert_eq!(report.discordant_pairs[0].task, "t-lose");
    assert_eq!(report.discordant_pairs[1].task, "t-win");
    assert!(report.discordant_pairs[1].frozen_only());
    assert!(!report.discordant_pairs[0].frozen_only());
}

#[test]
fn empty_input_is_honest_null_report() {
    let report = analyze_phase0(&[], &[], None);
    assert_eq!(report.records_total, 0);
    assert_eq!(report.failures_total, 0);
    assert_eq!(report.convention_share, None);
    assert_eq!(report.checker_read_rate, None);
    assert_eq!(report.unique_lessons.global_distinct_included, None);
    assert!(report.unique_lessons.reason.is_some());
    assert!(report.reads_by_arm.is_empty());
    assert!(report.discordant_pairs.is_empty());
    let json = report.to_json();
    for key in [
        "\"convention_share\": null",
        "\"checker_read_rate\": null",
        "\"global_distinct_included\": null",
    ] {
        assert!(json.contains(key), "missing {key} in:\n{json}");
    }
    let md = report.to_markdown();
    assert!(md.contains("not derivable"), "{md}");
    // JSON round-trip: the report is plain serializable data.
    let parsed: primecortex_eval::Phase0Report =
        serde_json::from_str(&json).expect("report JSON round-trips");
    assert_eq!(parsed, report);
}

#[test]
fn session_id_convention_matches_pilot_runner() {
    assert_eq!(
        pilot_session_id("manifest-weekly-report", PilotArm::Off, 1),
        "pilot-manifest-weekly-report-off-seed1"
    );
    assert_eq!(
        pilot_session_id("a/b c", PilotArm::Frozen, 42),
        "pilot-a_b_c-frozen-seed42"
    );
}

#[test]
fn lesson_injections_read_from_session_store() {
    let store = SessionStore::in_memory().expect("in-memory store");
    let frozen_s1 = pilot_session_id("manifest-a", PilotArm::Frozen, 1);
    let rows = vec![
        injection(&frozen_s1, "lesson", "L1", true),
        injection(&frozen_s1, "lesson", "L2", true),
        injection(&frozen_s1, "lesson", "L1", true),
    ];
    store
        .record_turn_injections(&rows)
        .expect("record injections");
    let (read_back, notes) = read_lesson_injections(&store, std::slice::from_ref(&frozen_s1));
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(read_back.len(), 3);

    let records = vec![record("manifest-a", PilotArm::Frozen, 1, true, None)];
    let report = analyze_phase0(&records, &[], Some(&read_back));
    assert_eq!(report.unique_lessons.global_distinct_included, Some(2));
    assert_eq!(
        report.unique_lessons.distinct_included_by_task["manifest-a"],
        Some(2)
    );

    // Unknown session reads empty (never errors), so no notes.
    let (none_rows, none_notes) = read_lesson_injections(&store, &["no-such-session".to_owned()]);
    assert!(none_rows.is_empty() && none_notes.is_empty());
}

#[test]
fn markdown_summary_carries_findings_and_honest_nones() {
    let records = vec![
        record(
            "manifest-a",
            PilotArm::Off,
            1,
            false,
            Some("taskbank: goal present but not counted (checker counted 0 new items)"),
        ),
        record("manifest-a", PilotArm::Frozen, 1, true, None),
    ];
    let report = analyze_phase0(&records, &[], None);
    let md = report.to_markdown();
    assert!(md.contains("| convention | 1 |"), "{md}");
    assert!(
        md.contains("Convention share of failures: 1.000 (1/1)"),
        "{md}"
    );
    assert!(md.contains("| manifest-a | 1 | 1 |"), "{md}");
    assert!(md.contains("Checker-read rate: not derivable"), "{md}");
    assert!(
        md.contains("Distinct included lesson ids: not derivable"),
        "{md}"
    );
    assert!(md.contains("1 discordant pair"), "{md}");
}
