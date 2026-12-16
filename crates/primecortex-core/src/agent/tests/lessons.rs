//! Agent tests: lessons.

use std::sync::Mutex;

use primecortex_tools::ToolContext;

use super::super::*;

use super::common::*;

pub(super) fn stored_lesson(
    memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
    id: &str,
) -> primecortex_memory::Lesson {
    memory
        .lock()
        .expect("lock")
        .get_lesson(id)
        .expect("get")
        .expect("seeded lesson row")
}

/// Flip a seeded lesson's pc24 `force` flag through the public
/// upsert path (replace preserves counters/probation).
pub(super) fn set_lesson_force(
    memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
    id: &str,
    force: bool,
) {
    let mut row = stored_lesson(memory, id);
    row.force = force;
    memory
        .lock()
        .expect("lock")
        .upsert_lesson(&row)
        .expect("set force");
}

pub(super) fn lesson_rows(
    store: &crate::session_store::SessionStore,
    session: &str,
) -> Vec<crate::session_store::TurnInjection> {
    store
        .turn_injections(session)
        .expect("read injections")
        .into_iter()
        .filter(|r| r.kind == "lesson")
        .collect()
}

#[tokio::test]
async fn holdout_arm_injects_nothing_but_logs_shadow_rows() {
    // Opus Runde 6 Q4 shadow retrieval, first-touch path (same
    // rig as the Off/ReadOnly mode test): retrieval runs, the
    // would-be injection logs `included=false` with provenance
    // `store:shadow`, NO lesson row is included, and the prompt
    // never carries the lesson text. Counters stay put
    // (nothing rendered => no attribution), matching the seed's
    // graduated 20/20/0 (Wave 4 threshold).
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-holdout-shadow");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        lesson_store_mode: LessonStoreMode::Holdout,
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            Some(call_req(
                "c2",
                "fs.read",
                serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-holdout".to_owned(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, "s-lesson-holdout");
    assert!(
        !rows.iter().any(|r| r.included),
        "holdout must inject NOTHING (no included=true lesson rows): {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.item_id == lesson_id && !r.included && r.provenance == "store:shadow"),
        "shadow rows must exist for the would-be injection: {rows:?}"
    );
    let after = stored_lesson(&memory, &lesson_id);
    assert_eq!(
        (after.injections, after.helpful, after.harmful),
        (20, 20, 0),
        "holdout: no rendered lesson => no attribution moves"
    );
    // Wave 4 shadow evidence: holdout `store:shadow` rows increment
    // `shadow_eligible` (holdout allows writes; counters above stay).
    assert!(
        after.shadow_eligible >= 1,
        "holdout shadow row must increment shadow_eligible: {after:?}"
    );
}

#[test]
fn holdout_assignment_deterministic_blocked_and_split() {
    use crate::session_store::HoldoutArm;
    // Same session + project => same arm, every call.
    let a = assign_holdout_arm("s-1", "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT);
    let b = assign_holdout_arm("s-1", "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT);
    assert_eq!(a, b, "assignment is a pure function");
    // Edges: 0% never holds out, 100% always.
    assert_eq!(
        assign_holdout_arm("s-1", "/tmp/proj", 0, "x"),
        HoldoutArm::On
    );
    assert_eq!(
        assign_holdout_arm("s-1", "/tmp/proj", 100, "x"),
        HoldoutArm::Holdout
    );
    assert_eq!(
        assign_holdout_arm("s-1", "/tmp/proj", 250, "x"),
        HoldoutArm::Holdout,
        "pct clamps to 100"
    );
    // Blocked by project: over many ids, BOTH arms occur in each
    // project (the cwd is in the preimage, so ids re-draw per
    // project instead of one global arm per id).
    for cwd in ["/tmp/proj-a", "/tmp/proj-b"] {
        let arms: std::collections::HashSet<_> = (0..200)
            .map(|i| assign_holdout_arm(&format!("s-{i}"), cwd, 50, DEFAULT_HOLDOUT_SALT))
            .collect();
        assert_eq!(arms.len(), 2, "{cwd}: both arms occur");
    }
    // Roughly the requested split at pct=50 over 400 ids.
    let holdout = (0..400)
        .filter(|i| {
            assign_holdout_arm(&format!("s-{i}"), "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT)
                == HoldoutArm::Holdout
        })
        .count();
    assert!(
        (140..=260).contains(&holdout),
        "50% split over 400 ids, got {holdout}"
    );
    // pct parsing: digits only, 0..=100.
    assert_eq!(parse_holdout_pct(Some("20")), Some(20));
    assert_eq!(parse_holdout_pct(Some(" 0 ")), Some(0));
    assert_eq!(parse_holdout_pct(Some("101")), None);
    assert_eq!(parse_holdout_pct(Some("-5")), None);
    assert_eq!(parse_holdout_pct(Some("abc")), None);
    assert_eq!(parse_holdout_pct(None), None);
}

#[test]
fn holdout_report_synthetic_rates_and_none_cases() {
    use crate::session_store::{HoldoutArm, HoldoutSessionInput, MistakeSignature, holdout_report};
    let sig = |fp: &str| {
        MistakeSignature::from_error_parts("not_found", "fs.read", fp, Some("crates/**".to_owned()))
    };
    let other = |fp: &str| MistakeSignature::from_error_parts("timeout", "shell.run", fp, None);
    let mk = |id: &str,
              arm: Option<HoldoutArm>,
              eligible: Vec<MistakeSignature>,
              occurred: Option<Vec<MistakeSignature>>| HoldoutSessionInput {
        session_id: id.to_owned(),
        arm,
        eligible_signatures: eligible,
        occurred_signatures: occurred,
    };
    let sessions = vec![
        // on: eligible, repeated (path/number variants normalize equal)
        mk(
            "on-1",
            Some(HoldoutArm::On),
            vec![sig("ENOENT crates/a.rs:42 missing")],
            Some(vec![sig("ENOENT crates/b.rs:7 missing")]),
        ),
        // on: eligible, NOT repeated, but a new signature occurred
        mk(
            "on-2",
            Some(HoldoutArm::On),
            vec![sig("ENOENT crates/a.rs missing")],
            Some(vec![other("request timed out after 30s")]),
        ),
        // on: no eligible lessons
        mk("on-3", Some(HoldoutArm::On), vec![], Some(vec![])),
        // holdout: eligible (shadow), repeated
        mk(
            "ho-1",
            Some(HoldoutArm::Holdout),
            vec![sig("ENOENT crates/a.rs missing")],
            Some(vec![sig("ENOENT crates/a.rs missing")]),
        ),
        // holdout: no eligible lessons
        mk("ho-2", Some(HoldoutArm::Holdout), vec![], Some(vec![])),
        // unassigned: ignored by every arm rate
        mk(
            "legacy",
            None,
            vec![sig("ENOENT crates/a.rs missing")],
            Some(vec![sig("ENOENT crates/a.rs missing")]),
        ),
    ];
    let report = holdout_report(&sessions);
    assert_eq!(report.total_sessions, 6);
    assert_eq!(report.assigned_sessions, 5);
    assert_eq!((report.on.sessions, report.on.eligible_sessions), (3, 2));
    assert_eq!(
        (report.holdout.sessions, report.holdout.eligible_sessions),
        (2, 1)
    );
    assert_eq!(
        report.on.repeat_rate,
        Some(0.5),
        "1 of 2 on-eligible repeated"
    );
    assert_eq!(report.holdout.repeat_rate, Some(1.0));
    // on-2 has a new signature; on-1 only the repeated one;
    // on-3 none. Denominator = all 3 on-sessions with data.
    assert_eq!(report.on.new_signature_rate, Some(1.0 / 3.0));
    assert_eq!(report.holdout.new_signature_rate, Some(0.0));
    // 2 of 5 assigned sessions had zero eligible lessons.
    assert_eq!(report.fraction_zero_eligible, Some(0.4));

    // None cases: missing occurrence data poisons the arm rate;
    // no assigned sessions => fraction is None.
    let poisoned = vec![
        mk(
            "on-1",
            Some(HoldoutArm::On),
            vec![sig("ENOENT missing")],
            Some(vec![]),
        ),
        mk(
            "on-2",
            Some(HoldoutArm::On),
            vec![sig("ENOENT missing")],
            None,
        ),
    ];
    let r = holdout_report(&poisoned);
    assert_eq!(
        r.on.repeat_rate, None,
        "missing occurrence data => honest None"
    );
    assert_eq!(r.on.new_signature_rate, None);
    assert_eq!(r.holdout.repeat_rate, None, "empty arm => None, not 0.0");
    assert_eq!(r.fraction_zero_eligible, Some(0.0));

    let empty = holdout_report(&[]);
    assert_eq!(empty.assigned_sessions, 0);
    assert_eq!(empty.fraction_zero_eligible, None);
    assert_eq!(empty.on.repeat_rate, None);

    let unassigned = holdout_report(&[mk("x", None, vec![], Some(vec![]))]);
    assert_eq!(unassigned.fraction_zero_eligible, None);
}

#[test]
fn lesson_probation_hash_deterministic_and_balanced() {
    assert_eq!(
        lesson_probation_admitted("s-1", "lesson-1"),
        lesson_probation_admitted("s-1", "lesson-1"),
        "same (session, lesson) -> same decision"
    );
    assert_eq!(
        lesson_probation_admitted("s-2", "lesson-9"),
        lesson_probation_admitted("s-2", "lesson-9")
    );
    let admitted = (0..200)
        .filter(|i| lesson_probation_admitted("s-probe", &format!("lesson-{i}")))
        .count();
    assert!(
        (60..=140).contains(&admitted),
        "p=0.5 gate admits roughly half, got {admitted}/200"
    );
}

#[test]
fn lesson_followed_proxy_requires_concrete_action_key() {
    let exclude = lesson_exclude_tokens("crates/foo/widget.rs", "crates/foo/**");
    // Touching the triggering path alone never earns credit
    // (the tautological proxy, Opus Runde 3).
    assert!(
        !lesson_followed(
            "verify crates/foo/widget.rs carefully",
            &exclude,
            &["{\"path\":\"crates/foo/widget.rs\"}".to_owned()],
        ),
        "path-touch only must not count as followed"
    );
    // A concrete symbol from the lesson in a LATER call does.
    assert!(
        lesson_followed(
            "verify widget_check_symbol first",
            &exclude,
            &["{\"path\":\"notes/widget_check_symbol.txt\"}".to_owned()],
        ),
        "concrete action key in later arguments counts"
    );
    // Generic prose has no action predicate: no credit.
    assert!(
        !lesson_followed(
            "always read the file carefully before editing",
            &exclude,
            &["{\"path\":\"crates/foo/widget.rs\"}".to_owned()],
        ),
        "no concrete key -> never followed"
    );
}

#[tokio::test]
async fn lesson_first_touch_injects_once_per_scope_and_attributes() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-first-touch");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    assert!(
        !stored_lesson(&memory, &lesson_id).probation,
        "graduated seed"
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        // Wave 4 item 10: attribution task_passed needs verification
        // evidence — attested via the explicit checker channel.
        explicit_outcome_signal: Some(true),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            Some(call_req(
                "c2",
                "fs.read",
                serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-first-touch".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, "s-lesson-first-touch");
    assert!(
        rows.iter().any(|r| r.item_id == lesson_id && r.included),
        "first touch must inject the scoped lesson: {rows:?}"
    );
    assert!(
        rows.iter().all(|r| r.step >= 1),
        "lesson visible only from the call after the touch: {rows:?}"
    );
    // Second touch of the same scope (step 2's read was in
    // another dir; the crates/foo lesson must not re-inject):
    // exactly one row per post-injection provider call.
    for step in [1i64, 2] {
        assert_eq!(
            rows.iter()
                .filter(|r| r.step == step && r.item_id == lesson_id)
                .count(),
            1,
            "one lesson row at step {step}: {rows:?}"
        );
    }
    let after = stored_lesson(&memory, &lesson_id);
    assert_eq!(
        (after.injections, after.helpful, after.harmful),
        (21, 20, 0),
        "attribution (T52): followed + verified-pass with no baseline is Neutral; \
         injections move once (seed 20 + 1)"
    );
}

#[tokio::test]
async fn lesson_task_start_injects_from_prompt_path_without_path_credit() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-task-start");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "TASKSTARTMARKER verify widget_check_symbol first",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::TaskStart,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-task-start".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "inspect crates/foo/widget.rs please", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, "s-lesson-task-start");
    assert!(
        rows.iter()
            .any(|r| r.item_id == lesson_id && r.included && r.step == 0),
        "task_start lesson rides the first provider call: {rows:?}"
    );
    let after = stored_lesson(&memory, &lesson_id);
    assert_eq!(
        (after.injections, after.helpful, after.harmful),
        (21, 20, 0),
        "re-reading the triggering path alone earns NO followed credit (seed graduated 20 + 1)"
    );
}

#[tokio::test]
async fn lesson_probation_withheld_never_renders() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-probation-withheld");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "PROBEMARKER verify widget_check_symbol",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        false,
    );
    assert!(
        stored_lesson(&memory, &lesson_id).probation,
        "seed on probation"
    );
    let session_id = (0..1000)
        .find_map(|n| {
            let s = format!("s-probe-withheld-{n}");
            (!lesson_probation_admitted(&s, &lesson_id)).then_some(s)
        })
        .expect("a withheld session exists");
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: session_id.clone(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, &session_id)
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        !rows.iter().any(|r| r.included),
        "withheld (session, lesson) = ZERO included=true rows: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| !r.included && r.provenance == "store:probation"),
        "withheld lesson logs a shadow row: {rows:?}"
    );
    assert_eq!(stored_lesson(&memory, &lesson_id).injections, 0);
    // Wave 4 shadow evidence: the probation-withheld row increments
    // `shadow_eligible` (writes-allowed mode), attribution untouched.
    assert!(
        stored_lesson(&memory, &lesson_id).shadow_eligible >= 1,
        "probation shadow row must increment shadow_eligible"
    );
}

#[tokio::test]
async fn lesson_on_failure_injects_after_real_error() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-on-failure");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "ERRMARKER widen the unique context when old_string is absent",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("old_string not found in crates/foo/widget.rs"),
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            Some(call_req(
                "c2",
                "fs.edit",
                serde_json::json!({
                    "path": "crates/foo/widget.rs",
                    "old_string": "ABSENT",
                    "new_string": "replacement",
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-on-failure".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "patch the widget", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, "s-lesson-on-failure");
    assert!(
        rows.iter().any(|r| r.item_id == lesson_id && r.included),
        "on-failure lesson must inject after the real error: {rows:?}"
    );
    assert!(
        rows.iter().all(|r| r.step >= 2),
        "error lesson visible only after the failing call: {rows:?}"
    );
}

#[tokio::test]
async fn lesson_on_failure_ignores_read_errors() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-read-error-gate");
    let lesson_id = seed_lesson(
        &memory,
        "READERRMARKER create the missing handler file crates/foo/handler.rs first",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("fs.read crates/foo/missing.rs: No such file or directory"),
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/missing.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-read-gate".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read the missing file", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-read-gate")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.is_empty(),
        "read exploration errors never trigger on-failure lessons: {rows:?}"
    );
    assert_eq!(
        stored_lesson(&memory, &lesson_id).injections,
        20,
        "read-gated lesson is never attributed (seed graduated at 20, Wave 4)"
    );
}

#[tokio::test]
async fn lesson_fresh_workspace_matching_touch_renders_despite_missing_prefix() {
    // LEARN-2 (transfer, was the stale-block test): the touch path
    // `crates/gone/deep.rs` matches the lesson scope, so the lesson
    // renders in a fresh workspace even though `crates/gone/` does
    // not exist yet — the target may be exactly what the task is
    // about to create.
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-stale");
    let lesson_id = seed_lesson(
        &memory,
        "STALEMARKER verify widget_check_symbol",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/gone/deep.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-stale".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the gone file", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-stale")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.iter().any(|r| r.included),
        "scope-matching touch renders despite the missing prefix: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.provenance == "store:stale"),
        "matching trigger is never stale-logged: {rows:?}"
    );
    assert_eq!(
        stored_lesson(&memory, &lesson_id).injections,
        21,
        "rendered lesson is attributed (20 seed + 1)"
    );
}

#[tokio::test]
async fn lesson_genuinely_stale_scope_on_failure_logged_not_rendered() {
    // LEARN-2 (really stale): on-failure injection has no matching
    // triggering path, so a lesson whose scope prefix is gone from
    // this workspace still logs store:stale and never renders.
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-stale-on-failure");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        "STALEERRMARKER widen the unique context when old_string is absent",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("old_string not found in crates/foo/widget.rs"),
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.edit",
                serde_json::json!({
                    "path": "crates/foo/widget.rs",
                    "old_string": "ABSENT",
                    "new_string": "replacement",
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-stale-on-failure".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "patch the widget", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-stale-on-failure")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.iter()
            .any(|r| !r.included && r.provenance == "store:stale"),
        "genuinely stale scope logs included=false reason=stale: {rows:?}"
    );
    assert!(!rows.iter().any(|r| r.included), "stale never renders");
    assert_eq!(
        stored_lesson(&memory, &lesson_id).injections,
        20,
        "stale lessons are not attributed (seed graduated at 20, Wave 4)"
    );
}

#[tokio::test]
async fn lesson_budget_dropped_at_shared_hard_cap() {
    // LEARN-7 (was Wave 4 dedicated-budget rendering): ONE hard
    // cap — harness notes fill the shared 6_000-char pool, so the
    // lesson plans against the ~0 chars of shared room left and is
    // budget-dropped (logged `store:budget`), never appended past
    // the cap. The dedicated 1_200-char budget still applies too.
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-budget");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        &format!("BUDGETMARKER crates/foo/widget.rs {}", "x".repeat(200)),
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        // Fills the shared learned-context pool to ~5_950 of 6_000
        // chars — under the pre-Wave-4 shared plan this starved the
        // lesson; the dedicated budget must render it anyway.
        harness_notes: Some("n".repeat(5_950)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-budget".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-budget")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.iter()
            .any(|r| r.item_id == lesson_id && r.provenance == "store:budget" && !r.included),
        "lesson budget-dropped at the shared hard cap: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.item_id == lesson_id && r.included),
        "nothing renders past the 6,000-char hard cap: {rows:?}"
    );
}

#[tokio::test]
async fn lesson_force_scope_mismatch_injects_despite_probation_withhold() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-force-scope");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    // Both lessons scope to `*.sql` (extension mismatch with the
    // `.rs` prompt path, never stale: no literal prefix) and sit
    // on probation. Only the force twin may render.
    let force_id = seed_lesson(
        &memory,
        "FORCEMARKER verify widget_check_symbol first",
        "*.sql",
        primecortex_memory::LessonTrigger::TaskStart,
        None,
        false,
    );
    set_lesson_force(&memory, &force_id, true);
    let plain_id = seed_lesson(
        &memory,
        "PLAINMARKER verify widget_check_symbol first",
        "*.sql",
        primecortex_memory::LessonTrigger::TaskStart,
        None,
        false,
    );
    assert!(stored_lesson(&memory, &force_id).probation);
    assert!(stored_lesson(&memory, &force_id).force);
    // A session the probation hash WITHHOLDS for the force
    // lesson: force must bypass the gate anyway (pc24).
    let session_id = (0..1000)
        .find_map(|n| {
            let s = format!("s-force-withheld-{n}");
            (!lesson_probation_admitted(&s, &force_id)).then_some(s)
        })
        .expect("a withheld session exists");
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: session_id.clone(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "inspect crates/foo/widget.rs please", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, &session_id);
    assert!(
        rows.iter().any(|r| r.item_id == force_id && r.included),
        "force lesson renders despite scope mismatch + probation withhold: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.item_id == plain_id && r.included),
        "plain scope-mismatched twin never renders: {rows:?}"
    );
    assert_eq!(
        stored_lesson(&memory, &force_id).injections,
        1,
        "rendered force lesson earns its (not-followed) attribution"
    );
}

#[tokio::test]
async fn lesson_force_and_plain_twins_skip_stale_on_matching_touch() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-force-stale");
    // Both lessons scope to the non-existent `crates/gone/**` and
    // are graduated. LEARN-2: the touch path matches the scope, so
    // NEITHER twin is stale-blocked in this fresh workspace (the
    // plain twin transfers now; force semantics are proven
    // separately on the on-failure path). T35 dose: up to 3
    // lessons render per turn, so both twins render here.
    let force_id = seed_lesson(
        &memory,
        "FORCESTALEMARKER verify widget_check_symbol",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    set_lesson_force(&memory, &force_id, true);
    let plain_id = seed_lesson(
        &memory,
        "PLAINSTALEMARKER verify widget_check_symbol",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    assert!(!stored_lesson(&memory, &force_id).probation);
    assert!(stored_lesson(&memory, &force_id).force);
    assert!(!stored_lesson(&memory, &plain_id).force);
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/gone/deep.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-force-stale".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the gone file", &ctx)
        .await
        .expect("turn");
    let rows = lesson_rows(&store, "s-lesson-force-stale");
    assert!(
        !rows.iter().any(|r| r.provenance == "store:stale"),
        "matching touch is never stale-blocked in a fresh workspace: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.item_id == force_id && r.included)
            && rows.iter().any(|r| r.item_id == plain_id && r.included),
        "both twins render on the matching touch (T35 top-k=3): {rows:?}"
    );
    let force_injections = stored_lesson(&memory, &force_id).injections;
    let plain_injections = stored_lesson(&memory, &plain_id).injections;
    assert_eq!(
        force_injections + plain_injections,
        42,
        "both twins attributed (20 seed each + 2 rendered): force={force_injections} plain={plain_injections}"
    );
}

#[tokio::test]
async fn lesson_force_stale_scope_budget_dropped_at_hard_cap() {
    // LEARN-7 (was Wave 4 dedicated-budget rendering): force still
    // bypasses the stale check (no `store:stale` row), but the ONE
    // hard cap applies to force lessons too — with the shared pool
    // full the lesson is budget-dropped, not appended past 6,000.
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-force-stale-budget");
    let lesson_id = seed_lesson(
        &memory,
        &format!(
            "FORCESTALEBUDGETMARKER crates/gone/deep.rs {}",
            "x".repeat(200)
        ),
        "crates/gone/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    set_lesson_force(&memory, &lesson_id, true);
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        // Fills the shared learned pool to ~5_950 of 6_000 chars —
        // the dedicated lesson budget is not starved by it.
        harness_notes: Some("n".repeat(5_950)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/gone/deep.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-force-stale-budget".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the gone file", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-force-stale-budget")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.iter()
            .any(|r| r.item_id == lesson_id && r.provenance == "store:budget" && !r.included),
        "force lesson budget-dropped at the shared hard cap: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.item_id == lesson_id && r.included),
        "force does not bypass the hard cap: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.provenance == "store:stale"),
        "no stale row for a force lesson: {rows:?}"
    );
}

#[tokio::test]
async fn lesson_force_on_failure_stale_scope_now_injects() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-force-on-failure-stale");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
    let force_id = seed_lesson(
        &memory,
        "FORCEERRMARKER widen the unique context when old_string is absent",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("old_string not found in crates/foo/widget.rs"),
        true,
    );
    set_lesson_force(&memory, &force_id, true);
    let plain_id = seed_lesson(
        &memory,
        "PLAINERRMARKER widen the unique context when old_string is absent",
        "crates/gone/**",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("old_string not found in crates/foo/widget.rs"),
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            Some(call_req(
                "c2",
                "fs.edit",
                serde_json::json!({
                    "path": "crates/foo/widget.rs",
                    "old_string": "ABSENT",
                    "new_string": "replacement",
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-force-on-failure-stale".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "patch the widget", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let rows = lesson_rows(&store, "s-lesson-force-on-failure-stale");
    assert!(
        rows.iter()
            .any(|r| r.item_id == force_id && r.included && r.provenance == "store"),
        "on-failure force lesson bypasses stale check: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| { r.item_id == plain_id && !r.included && r.provenance == "store:stale" }),
        "on-failure plain twin stays stale-blocked: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.item_id == plain_id && r.included),
        "stale plain on-failure lesson never renders"
    );
}

#[tokio::test]
async fn lesson_force_budget_dropped_when_pool_full() {
    // LEARN-7 (was Wave 4): force does NOT bypass the shared hard
    // cap — with the pool full the force lesson is budget-dropped
    // like any other (force bypasses stale/probation only).
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-force-budget");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    let lesson_id = seed_lesson(
        &memory,
        &format!("FORCEBUDGETMARKER crates/foo/widget.rs {}", "x".repeat(200)),
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    set_lesson_force(&memory, &lesson_id, true);
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        // Fills the shared learned pool to ~5_950 of 6_000 chars,
        // exactly like the non-force dedicated-budget test.
        harness_notes: Some("n".repeat(5_950)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-force-budget".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    let rows: Vec<_> = lesson_rows(&store, "s-lesson-force-budget")
        .into_iter()
        .filter(|r| r.item_id == lesson_id)
        .collect();
    assert!(
        rows.iter()
            .any(|r| r.item_id == lesson_id && r.provenance == "store:budget" && !r.included),
        "force lesson budget-dropped at the shared hard cap: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.item_id == lesson_id && r.included),
        "force does not bypass the hard cap: {rows:?}"
    );
}

#[tokio::test]
async fn lesson_store_modes_off_and_readonly_inject_and_freeze_semantics() {
    // Opus Runde 3 store modes, first-touch path (same rig as
    // `lesson_first_touch_injects_once_per_scope_and_attributes`):
    // Off injects NOTHING (not even log rows) and moves no
    // counters; ReadOnly injects+logs but the frozen store is
    // byte-identical afterwards (counters + snapshot hash).
    for (mode, label) in [
        (LessonStoreMode::Off, "off"),
        (LessonStoreMode::ReadOnly, "readonly"),
    ] {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir(&format!("lesson-mode-{label}"));
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        let snapshot_before = memory
            .lock()
            .expect("lock")
            .lesson_store_snapshot_hash()
            .expect("snapshot before");
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            lesson_store_mode: mode,
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.read",
                    serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: format!("s-lesson-mode-{label}"),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{label}: {out:?}");
        let rows = lesson_rows(&store, &format!("s-lesson-mode-{label}"));
        let after = stored_lesson(&memory, &lesson_id);
        let snapshot_after = memory
            .lock()
            .expect("lock")
            .lesson_store_snapshot_hash()
            .expect("snapshot after");
        assert_eq!(
            (after.injections, after.helpful, after.harmful),
            (20, 20, 0),
            "{label}: counters must not move (seed graduated at 20/20/0, Wave 4 threshold)"
        );
        assert_eq!(
            snapshot_after, snapshot_before,
            "{label}: frozen/off store stays byte-identical"
        );
        if mode == LessonStoreMode::Off {
            assert!(
                rows.is_empty(),
                "off: no lesson injection log rows at all: {rows:?}"
            );
        } else {
            assert!(
                rows.iter().any(|r| r.item_id == lesson_id && r.included),
                "readonly: lesson still injects from the frozen store: {rows:?}"
            );
        }
    }
}

#[tokio::test]
async fn lesson_store_modes_off_and_readonly_refuse_distilled_writes() {
    // Same costly rig as `costly_success_writes_verified_lesson_to_store`
    // (recovered tool error -> costly reflection -> distilled
    // lesson attempt): the reflection still fires under both
    // non-writing modes, but NO lesson lands in the store.
    // (ReadWrite regression stays green in the positive test.)
    for (mode, label) in [
        (LessonStoreMode::Off, "off"),
        (LessonStoreMode::ReadOnly, "readonly"),
    ] {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        cfg.lesson_store_mode = mode;
        let dir = temp_dir(&format!("lesson-write-mode-{label}"));
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("notes/note.txt"), "loop body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "notes/note.txt" }),
                )),
                Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: format!("s-lesson-write-mode-{label}"),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{label}: {out:?}");
        let stored = store
            .list_reflections(&format!("s-lesson-write-mode-{label}"), 10)
            .expect("list");
        assert_eq!(
            stored.len(),
            1,
            "{label}: costly reflection fired: {stored:?}"
        );
        let guard = memory.lock().expect("lock");
        assert!(
            guard
                .lessons_for_scope("notes/note.txt")
                .expect("scope")
                .is_empty(),
            "{label}: distilled write refused by the mode gate"
        );
        assert!(
            guard
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty(),
            "{label}: no lesson written anywhere"
        );
    }
}

/// Distinct included lesson ids in a turn's injection rows.
fn included_lesson_ids(rows: &[crate::session_store::TurnInjection]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for row in rows.iter().filter(|r| r.included) {
        if !ids.contains(&row.item_id) {
            ids.push(row.item_id.clone());
        }
    }
    ids
}

#[tokio::test]
async fn scope_event_renders_up_to_three_lessons_t35_dose() {
    // T35 dose: up to 3 lessons render per turn within the
    // existing budgets (was 1 per scope event in Wave 4).
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-dose-scope");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    let first_id = seed_lesson(
        &memory,
        "DOSEONE verify widget_check_symbol in crates/foo/widget.rs",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let second_id = seed_lesson(
        &memory,
        "DOSETWO verify widget_check_symbol in crates/foo/widget.rs",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-dose-scope".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect the widget", &ctx)
        .await
        .expect("turn");
    let rows = lesson_rows(&store, "s-lesson-dose-scope");
    let included = included_lesson_ids(&rows);
    assert_eq!(
        included.len(),
        2,
        "both seeded lessons render under the T35 top-k=3 dose: {rows:?}"
    );
    assert!(
        included.contains(&first_id) && included.contains(&second_id),
        "both seeded lessons render: {included:?}"
    );
}

#[tokio::test]
async fn error_event_renders_up_to_three_on_exact_tier_t35_dose() {
    // T35 dose: on an exact-tier first match, up to 3 lessons
    // render in the on-failure event (was 2 in Wave 4).
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("lesson-dose-error");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
    // The fs.edit dispatch error surfaces as
    // "invalid input: fs.edit: old_string not found in <path>"; seed
    // the exact tier against that full normalized form.
    let exact_sig = "invalid input: fs.edit: old_string not found in crates/foo/widget.rs";
    let exact_a = seed_lesson(
        &memory,
        "DOSEEXACTA widen the unique context when old_string is absent",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some(exact_sig),
        true,
    );
    let exact_b = seed_lesson(
        &memory,
        "DOSEEXACTB widen the unique context when old_string is absent",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some(exact_sig),
        true,
    );
    // Near-tier twin pair (7 of 8 normalized query tokens, Jaccard
    // 0.875, never exact): the exact pair ranks first, and one
    // near lesson fills the third T35 dose slot.
    let near_a = seed_lesson(
        &memory,
        "DOSENEARA widen the unique context when old_string is absent",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("invalid input fs.edit old_string not found in"),
        true,
    );
    let near_b = seed_lesson(
        &memory,
        "DOSENEARB widen the unique context when old_string is absent",
        "",
        primecortex_memory::LessonTrigger::OnFailure,
        Some("invalid input fs.edit old_string not found in"),
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            Some(call_req(
                "c2",
                "fs.edit",
                serde_json::json!({
                    "path": "crates/foo/widget.rs",
                    "old_string": "ABSENT",
                    "new_string": "replacement",
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-dose-error".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "patch the widget", &ctx)
        .await
        .expect("turn");
    let rows = lesson_rows(&store, "s-lesson-dose-error");
    let included = included_lesson_ids(&rows);
    // Exact tier ranks first, so both exact lessons render; one
    // near lesson takes the third slot (T35 dose cap = 3).
    assert!(
        included.contains(&exact_a) && included.contains(&exact_b),
        "exact-tier pair both render: {included:?} rows={rows:?}"
    );
    let near_included = [near_a, near_b]
        .iter()
        .filter(|id| included.contains(*id))
        .count();
    assert_eq!(
        near_included, 1,
        "exactly one near lesson fills the third slot: {included:?}"
    );
    assert_eq!(
        included.len(),
        3,
        "error event dose cap is 3 on exact tier: {rows:?}"
    );
}
