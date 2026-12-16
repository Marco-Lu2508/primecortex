//! `learning` subcommand: `report` reads the production-holdout
//! measurement (report + decision) and injection statistics from
//! the session/memory stores. This is the consumer for the holdout
//! machinery (report/power/decision): previously those had no
//! non-test caller (T9/E11-E12).

use super::*;

/// `primecortex learning verdict --session <id> (--passed|--failed)
/// [--steps N] [--data-dir DIR]`: record one external outcome
/// for a session and attribute it to every lesson rendered in
/// that session (T46). Idempotent: a second call for the same
/// session is a no-op with a message.
#[allow(clippy::too_many_lines)]
pub(crate) async fn cmd_learning_verdict(args: &[String]) -> anyhow::Result<()> {
    let (parsed, rest) = match super::learning_feedback::parse_verdict_args(args) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    let flags = parse_flags(&rest)?;
    let dir = data_dir(&flags);
    let sessions = open_session_store(&dir)?;
    let memory = open_memory_store(&dir)?;
    let verdict = primecortex_core::SessionVerdict {
        outcome: parsed.outcome,
        steps: parsed.steps,
        feedback: parsed.feedback.clone(),
        needs_reflection: parsed.needs_reflection,
    };
    let report = primecortex_core::record_session_verdict(
        &memory,
        &sessions,
        &parsed.session_id,
        verdict.clone(),
        &[],
        None,
    )?;
    if !report.applied {
        println!(
            "verdict already recorded for session {} (no-op)",
            parsed.session_id
        );
        return Ok(());
    }
    super::learning_feedback::run_verdict_reflection(
        &memory,
        &sessions,
        &parsed.session_id,
        &verdict,
        &flags,
        &dir,
    )
    .await;
    println!(
        "verdict recorded for session {}: outcome={} steps={} lessons={}",
        parsed.session_id,
        parsed
            .outcome
            .map_or("unknown", |b| if b { "passed" } else { "failed" }),
        parsed
            .steps
            .map_or_else(|| "unknown".to_owned(), |s| s.to_string()),
        report.classified.len()
    );
    for (id, class) in &report.classified {
        println!("  {id}: {class:?}");
    }
    Ok(())
}

/// `primecortex learning report [--data-dir DIR] [--json]`:
/// prints holdout arm counts, the repeat-mistake report (with the
/// pre-registered decision), and lesson-injection statistics.
/// Read-only: opens stores without writing.
pub(crate) async fn cmd_learning(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub == "verdict" {
        return cmd_learning_verdict(&args[1..]).await;
    }
    if sub != "report" {
        eprintln!(
            "usage: primecortex learning report [--data-dir DIR] [--json] | verdict --session <id> (--passed|--failed) [--steps N]"
        );
        std::process::exit(2);
    }
    let json = args.iter().any(|a| a == "--json");
    let rest: Vec<String> = args[1..]
        .iter()
        .filter(|a| *a != "--json")
        .cloned()
        .collect();
    let flags = parse_flags(&rest)?;
    let dir = data_dir(&flags);
    let sessions = open_session_store(&dir)?;
    let memory = open_memory_store(&dir)?;

    // Lesson-id -> mistake-signature map for lessons reachable by a
    // root probe (global/`*.rs` scopes); lessons without a derivable
    // fingerprint are absent by design of the report loader.
    let mut signatures: std::collections::HashMap<String, primecortex_core::MistakeSignature> =
        std::collections::HashMap::new();
    if let Ok(lessons) = memory.lessons_for_scope("learning-report-probe.rs") {
        for lesson in &lessons {
            let sig = primecortex_core::MistakeSignature {
                class: String::new(),
                tool_name: String::new(),
                error_fingerprint: lesson.error_signature.clone().unwrap_or_default(),
                family_tag: (!lesson.scope_glob.is_empty()).then(|| lesson.scope_glob.clone()),
            };
            if !sig.error_fingerprint.is_empty() {
                signatures.insert(lesson.id.clone(), sig);
            }
        }
    }
    let inputs = sessions.holdout_session_inputs(&signatures)?;
    let report = primecortex_core::holdout_report(&inputs);
    let decision = report.decision_hint;
    let on_count = inputs
        .iter()
        .filter(|i| i.arm == Some(primecortex_core::HoldoutArm::On))
        .count();
    let holdout_count = inputs
        .iter()
        .filter(|i| i.arm == Some(primecortex_core::HoldoutArm::Holdout))
        .count();
    let unassigned = inputs.iter().filter(|i| i.arm.is_none()).count();

    // Injection stats: the TOTAL comes from the lessons table
    // counters the injector itself moves
    // (`record_injection_outcome`, once per rendered lesson per
    // turn); included/shadow split comes from the per-call
    // session injection log. (T35 item 6: the log-only total
    // read 0 on stores whose sessions were not holdout inputs.)
    let inj_total = lessons_table_injection_total(&memory);
    let (mut inj_included, mut inj_shadow) = (0usize, 0usize);
    for input in &inputs {
        if let Ok(rows) = sessions.turn_injections(&input.session_id) {
            for row in rows.iter().filter(|r| r.kind == "lesson") {
                if row.included {
                    inj_included += 1;
                }
                if row.provenance == primecortex_core::INJECTION_PROVENANCE_STORE_SHADOW {
                    inj_shadow += 1;
                }
            }
        }
    }

    let mode = if learning_enabled(&flags) {
        "on (opt-in)"
    } else {
        "off (default; enable with --learning, PRIMECORTEX_LEARNING=1, or config learning=true)"
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "learning_mode": mode,
                "holdout_pct_default": primecortex_core::DEFAULT_HOLDOUT_PCT,
                "arms": {"on": on_count, "holdout": holdout_count, "unassigned": unassigned},
                "report": {
                    "total_sessions": report.total_sessions,
                    "assigned_sessions": report.assigned_sessions,
                    "on": {
                        "sessions": report.on.sessions,
                        "eligible_sessions": report.on.eligible_sessions,
                        "repeat_rate": report.on.repeat_rate,
                        "new_signature_rate": report.on.new_signature_rate,
                    },
                    "holdout": {
                        "sessions": report.holdout.sessions,
                        "eligible_sessions": report.holdout.eligible_sessions,
                        "repeat_rate": report.holdout.repeat_rate,
                        "new_signature_rate": report.holdout.new_signature_rate,
                    },
                    "fraction_zero_eligible": report.fraction_zero_eligible,
                    "decision": format!("{decision:?}"),
                },
                "injections": {
                    "lesson_total": inj_total,
                    "lesson_included": inj_included,
                    "lesson_shadow": inj_shadow,
                },
            }))?
        );
        return Ok(());
    }
    println!("learning: {mode}");
    println!(
        "holdout: default split {}% (PRIMECORTEX_HOLDOUT_PCT overrides); arms on={on_count} holdout={holdout_count} unassigned={unassigned}",
        primecortex_core::DEFAULT_HOLDOUT_PCT
    );
    println!("holdout report:");
    println!("  total_sessions:    {}", report.total_sessions);
    println!("  assigned_sessions: {}", report.assigned_sessions);
    println!(
        "  on: sessions={} eligible={} repeat_rate={:?} new_signature_rate={:?}",
        report.on.sessions,
        report.on.eligible_sessions,
        report.on.repeat_rate,
        report.on.new_signature_rate
    );
    println!(
        "  holdout: sessions={} eligible={} repeat_rate={:?} new_signature_rate={:?}",
        report.holdout.sessions,
        report.holdout.eligible_sessions,
        report.holdout.repeat_rate,
        report.holdout.new_signature_rate
    );
    println!(
        "  fraction_zero_eligible: {:?}",
        report.fraction_zero_eligible
    );
    println!("  decision: {decision:?}");
    println!("injections (lessons): total={inj_total} included={inj_included} shadow={inj_shadow}");
    Ok(())
}

/// Total lesson injections from the lessons-table counters (the
/// same source the injector writes via `record_injection_outcome`).
/// `0` on an unreadable/empty store.
pub(crate) fn lessons_table_injection_total(store: &primecortex_memory::MemoryStore) -> i64 {
    store
        .all_lessons()
        .map(|lessons| lessons.iter().map(|l| l.injections).sum())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // T35 item 6 red/green: a store whose lessons carry
    // injections (but with no holdout session log rows) must
    // report total > 0 — the old log-only count read 0.
    #[test]
    fn table_total_counts_lesson_injections_without_session_log() {
        let store = primecortex_memory::MemoryStore::in_memory().expect("store");
        let mut lesson = primecortex_memory::Lesson::new(
            "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
             first and re-run its checks until they pass again today.",
            primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_100),
        );
        lesson.scope_glob = "crates/foo/**".to_owned();
        let id = store.upsert_lesson(&lesson).expect("insert");
        for _ in 0..3 {
            store
                .record_injection_outcome(&id, false, primecortex_memory::InjectionOutcome::Unknown)
                .expect("record");
        }
        assert_eq!(lessons_table_injection_total(&store), 3);
    }
}
