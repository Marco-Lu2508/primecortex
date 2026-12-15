//! Agent tests: learning.

use primecortex_provider::fake::FakeProvider;
use std::sync::Mutex;

use primecortex_tools::{ToolContext, ToolRegistry};
use tokio_util::sync::CancellationToken;

use super::super::*;

use super::common::*;

/// Seed a visible `fam-migration-name` workspace (shape of
/// `migration-add-orders-email`): existing migrations, in-tree
/// checker under `tests/`.
pub(super) fn seed_migration_workspace(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("migrations")).expect("fixture dirs");
    std::fs::create_dir_all(dir.join("tests")).expect("fixture dirs");
    std::fs::write(
        dir.join("migrations/0001_initial.sql"),
        "-- initial schema\n",
    )
    .expect("fixture");
    std::fs::write(
        dir.join("migrations/0002_add_users.sql"),
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    )
    .expect("fixture");
    std::fs::write(
        dir.join("tests/check.rs"),
        "fn bank_check() { assert!(migrations/0003_add_orders_email.sql exists, \
         \"new migration not counted\"); }\n",
    )
    .expect("fixture");
}

pub(super) fn state_sig(
    repo: &str,
    paths: &[&str],
    class: &str,
    errors: &[&str],
) -> primecortex_memory::expel::StateSignature {
    primecortex_memory::expel::StateSignature {
        repo_id: repo.to_owned(),
        touched_paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        error_class: class.to_owned(),
        normalized_errors: errors.iter().map(|e| (*e).to_owned()).collect(),
    }
}

/// Count profile-fact rows in a test memory store (by the
/// `profile` tag). The ExpeL pool (pc8-learning wiring) shares
/// `profile_store` and writes `expel:*`-tagged trajectory rows
/// after every non-cancelled turn, so profile assertions count
/// tagged rows instead of raw store size/emptiness — the pool
/// rows are orthogonal to what these tests prove.
pub(super) fn profile_row_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> usize {
    memory
        .lock()
        .expect("lock")
        .recall("", 100)
        .expect("recall")
        .iter()
        .filter(|e| e.tags.iter().any(|t| t == crate::profile::PROFILE_TAG))
        .count()
}

#[tokio::test]
async fn cancel_during_self_refine_is_not_clean_and_writes_no_reflection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct RefineCanceller {
        token: CancellationToken,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for RefineCanceller {
        fn slug(&self) -> &str {
            "refine-canceller"
        }
        fn default_model(&self) -> &str {
            "refine-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let events = vec![
                    Ok(ProviderEvent::TextDelta("draft answer".to_owned())),
                    Ok(ProviderEvent::Done {
                        finish_reason: "stop".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }),
                ];
                return Ok(Box::pin(futures::stream::iter(events)));
            }
            // Feedback call: cancel on first poll, then yield text.
            // collect_model_text must surface the cancel (Ok(None)).
            let token = self.token.clone();
            Ok(Box::pin(futures::stream::once(async move {
                token.cancel();
                Ok::<ProviderEvent, PrimeCortexError>(ProviderEvent::TextDelta(
                    "feedback without stop marker".to_owned(),
                ))
            })))
        }
    }
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let token = CancellationToken::new();
    let cfg = AgentConfig {
        self_refine_rounds: 2,
        reflections: Some(Arc::clone(&store)),
        reflector_provider: Some(Arc::new(FakeProvider::text_only("SHOULD-NOT-BE-WRITTEN"))),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(RefineCanceller {
            token: token.clone(),
            calls: AtomicUsize::new(0),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refine-cancel".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn_cancellable(&mut history, "go", &ctx, token)
        .await
        .expect("turn");
    assert!(out.cancelled, "{out:?}");
    assert!(
        !out.finished_cleanly,
        "cancel during self-refine is never a clean finish: {out:?}"
    );
    let stored = store.list_reflections("s-refine-cancel", 10).expect("list");
    assert!(
        stored.is_empty(),
        "cancelled refine must not pool/reflect as success: {stored:?}"
    );
}

#[tokio::test]
async fn clean_turn_makes_no_reflector_call_tool_error_turn_does() {
    use primecortex_provider::fake::FakeProvider;
    // Part A: normal clean text turn (neutral label) -> zero
    // Reviewer calls, no reflection, no pool entry either side.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let counting = Arc::new(CountingProvider {
        text: "UNNEEDED-REFLECTION".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: Some(counting.clone()),
        profile_store: Some(Arc::clone(&memory)),
        // Default nudge interval (10): the extractor must also
        // stay silent on this first clean turn, so any Reviewer
        // call would have to come from reflection alone.
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-no-reflect".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hello there", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly && out.tools_run.is_empty(), "{out:?}");
    assert_eq!(
        counting.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "clean neutral turn must not call the Reviewer"
    );
    assert!(
        store
            .list_reflections("s-no-reflect", 10)
            .expect("list")
            .is_empty()
    );
    {
        let guard = memory.lock().expect("lock");
        for tag in [
            primecortex_memory::expel::POOL_SUCCESS_TAG,
            primecortex_memory::expel::POOL_FAILURE_TAG,
        ] {
            let mut q = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
            q.tags = vec![tag.to_owned()];
            assert!(
                guard.recall_scored(&q, 10).expect("recall").is_empty(),
                "neutral turn must not pool ({tag})"
            );
        }
    }
    // Part B: a denied tool call (tool error) then clean text ->
    // reflection fires with the neutral label.
    let store2 =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let counting2 = Arc::new(CountingProvider {
        text: "TOOL-ERROR-REFLECTION".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store2)),
        reflector_provider: Some(counting2.clone()),
        ..AgentConfig::default()
    };
    let provider = round_scripted(vec![
        Some(call_req("c1", "nope.tool", serde_json::json!({}))),
        None,
    ]);
    let agent = Agent::new(Arc::new(provider), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-toolerr-reflect".into(),
    };
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "hi again", &ctx)
        .await
        .expect("turn");
    assert!(
        counting2.calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "tool-error turn must call the Reviewer once"
    );
    let stored = store2
        .list_reflections("s-toolerr-reflect", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "one reflection: {stored:?}");
    assert_eq!(
        stored[0].trigger,
        crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "neutral" },
        "clean finish with tool errors labels neutral, not success"
    );
}

// --- pc12: costly-success distillation (fake providers only) ---

#[tokio::test]
async fn costly_success_steps_over_fallback_fires() {
    // (a) 15 executed reads + final text = 16 rounds, no store
    // history -> absolute fallback (>=15) fires, success-marked.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
    let dir = temp_dir("costly-steps");
    let mut rounds = Vec::new();
    for i in 0..15 {
        std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
        rounds.push(Some(call_req(
            &format!("c{i}"),
            "fs.read",
            serde_json::json!({ "path": format!("note{i}.txt") }),
        )));
    }
    rounds.push(None);
    let agent = Agent::new(Arc::new(round_scripted(rounds)), registry(), cfg);
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-steps".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read all the notes", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(out.steps >= 15, "steps={}", out.steps);
    assert_eq!(out.tools_run.len(), 15);
    // T9 verified-signal gate: steps-over-p50 ALONE (no error, no
    // correction) persists NO reflection and makes NO reviewer call;
    // the episode is measured by the holdout report instead. The
    // costly REASONS classification itself is unchanged (checked in
    // reflect::tests) — only narration is gated.
    let stored = store.list_reflections("s-costly-steps", 10).expect("list");
    assert_eq!(
        stored.len(),
        0,
        "steps-alone costly must not narrate: {stored:?}"
    );
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no reviewer call for steps-alone costly"
    );
}

#[tokio::test]
async fn costly_success_recovered_tool_error_fires_and_pools_as_success() {
    // (b) one executed read, one denied unknown tool, clean
    // finish: verified success with a recovered error. Pools as
    // success (never failure), trigger stays costly_success.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("costly-recovered");
    std::fs::write(dir.join("note.txt"), "loop body").expect("fixture");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            )),
            Some(call_req("c2", "nope.tool", serde_json::json!({}))),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-recovered".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the note", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(out.tools_run, vec!["fs.read".to_owned()]);
    let stored = store
        .list_reflections("s-costly-recovered", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(
        stored[0].trigger,
        crate::reflect::ReflectionTrigger::CostlySuccess {
            reasons: vec![crate::reflect::CostlySuccessReason::RecoveredToolError]
        }
    );
    assert_eq!(
        pool_count(&memory, primecortex_memory::expel::POOL_SUCCESS_TAG),
        1,
        "costly success pools as success"
    );
    assert_eq!(
        pool_count(&memory, primecortex_memory::expel::POOL_FAILURE_TAG),
        0,
        "costly success is never pooled as failure"
    );
}

#[tokio::test]
async fn costly_success_user_correction_fires_not_failure() {
    // (c) correction opening the turn + verified clean success:
    // trigger costly_success/UserCorrection, NOT the legacy
    // failure downgrade.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let cfg = costly_cfg(Arc::clone(&store), reviewer);
    let dir = temp_dir("costly-correction");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-correction".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "nein, lies zuerst die Datei note.txt", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let stored = store
        .list_reflections("s-costly-correction", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(
        stored[0].trigger,
        crate::reflect::ReflectionTrigger::CostlySuccess {
            reasons: vec![crate::reflect::CostlySuccessReason::UserCorrection]
        }
    );
}

#[tokio::test]
async fn costly_success_loop_guard_nudge_but_clean_finish_fires() {
    // (d) calls 1-2 execute, 3-4 are nudged, then the model
    // changes approach and finishes cleanly.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let cfg = costly_cfg(Arc::clone(&store), reviewer);
    let dir = temp_dir("costly-loop");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    let same = |id: &str| {
        Some(call_req(
            id,
            "fs.read",
            serde_json::json!({ "path": "note.txt" }),
        ))
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            same("c1"),
            same("c2"),
            same("c3"),
            same("c4"),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-loop".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(!out.loop_guard_stopped, "{out:?}");
    assert_eq!(out.tools_run.len(), 2, "only the first two calls executed");
    let stored = store.list_reflections("s-costly-loop", 10).expect("list");
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(
        stored[0].trigger,
        crate::reflect::ReflectionTrigger::CostlySuccess {
            reasons: vec![crate::reflect::CostlySuccessReason::LoopGuardHit]
        }
    );
}

#[tokio::test]
async fn cheap_clean_success_does_not_reflect() {
    // 1 executed read + text, plain prompt: a cheap success —
    // no Reviewer call, no stored reflection.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let cfg = costly_cfg(Arc::clone(&store), Arc::clone(&reviewer));
    let dir = temp_dir("costly-cheap");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-cheap".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the note", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "cheap success must not call the Reviewer"
    );
    assert!(
        store
            .list_reflections("s-costly-cheap", 10)
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn costly_success_cancel_never_fires() {
    // Pre-cancelled turn whose script would otherwise be costly
    // (tool rounds): no Reviewer call, no reflection, ever.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let cfg = costly_cfg(Arc::clone(&store), Arc::clone(&reviewer));
    let dir = temp_dir("costly-cancel");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![Some(call_req(
            "c1",
            "fs.read",
            serde_json::json!({ "path": "note.txt" }),
        ))])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-cancel".into(),
    };
    let token = CancellationToken::new();
    token.cancel();
    let mut history = Vec::new();
    let out = agent
        .run_turn_cancellable(&mut history, "nein, read it", &ctx, token)
        .await
        .expect("turn");
    assert!(out.cancelled, "{out:?}");
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "cancel must not call the Reviewer"
    );
    assert!(
        store
            .list_reflections("s-costly-cancel", 10)
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn reflect_async_learning_lands_after_the_turn_returns() {
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = Arc::new(CountingProvider {
        text: "ASYNC-MARKER reflection text".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: Some(reviewer),
        reflect_async: true,
        ..AgentConfig::default()
    };
    // User correction (verified signal) is the reflection trigger;
    // the worker reply is a quiet empty turn.
    let agent = Agent::new(
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("")),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-async-reflect".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "no, do it differently", &ctx)
        .await
        .expect("turn returns without waiting for learning");
    assert!(out.quiet_stop, "{out:?}");
    // The spawned pass lands asynchronously; yield until it does.
    let mut stored = Vec::new();
    for _ in 0..200 {
        stored = store.list_reflections("s-async-reflect", 10).expect("list");
        if !stored.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(stored.len(), 1, "async reflection landed: {stored:?}");
    assert!(
        stored[0].text.contains("ASYNC-MARKER"),
        "{}",
        stored[0].text
    );
}

#[test]
fn expel_slug_prefers_goal_then_cwd_plus_first_user_capped() {
    let hist = vec![Message::user("fix the flaky test please")];
    assert_eq!(
        expel_task_slug(&hist, "/repo/myapp"),
        "myapp-fix-the-flaky-test-please"
    );
    let goal_hist = vec![
        Message::user("Goal: Ship the release Friday"),
        Message::user("fix the flaky test please"),
    ];
    assert_eq!(
        expel_task_slug(&goal_hist, "/repo/myapp"),
        "ship-the-release-friday",
        "explicit goal wins over cwd+first-user"
    );
    let long = vec![Message::user("word ".repeat(40))];
    let slug = expel_task_slug(&long, "/repo/myapp");
    assert!(slug.chars().count() <= 60, "cap 60: {slug}");
    assert_eq!(expel_task_slug(&[], "/"), "turn");
}

#[tokio::test]
async fn costly_success_writes_verified_lesson_to_store() {
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("lesson-write-positive");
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
        session_id: "s-lesson-write".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the note", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let guard = memory.lock().expect("lock");
    let hits = guard.lessons_for_scope("notes/note.txt").expect("scope");
    assert_eq!(hits.len(), 1, "one distilled lesson: {hits:?}");
    let lesson = &hits[0];
    assert!(lesson.text.contains("COSTLY-DISTILLED"), "{}", lesson.text);
    assert_eq!(lesson.scope_glob, "notes/**");
    assert_eq!(
        lesson.trigger,
        primecortex_memory::LessonTrigger::FirstTouch
    );
    assert_eq!(lesson.provenance.trace_ref, "s-lesson-write");
    assert_eq!(lesson.provenance.source_session, "s-lesson-write");
    assert!(lesson.provenance.verified_outcome);
    assert!(lesson.probation, "fresh lessons start on probation");
    assert_eq!(
        (lesson.helpful, lesson.harmful, lesson.injections),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn costly_p50_override_suppresses_steps_trigger_against_fallback() {
    // Integration: 15 executed reads (the fallback-fires rig)
    // with a frozen override of 100 — steps (16) are not over
    // the frozen p50 and no other costly signal exists, so NO
    // costly reflection fires. Without the override this exact
    // rig fires (see `costly_success_steps_over_fallback_fires`).
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
    cfg.costly_success_p50_override = Some(100);
    let dir = temp_dir("costly-p50-override");
    let mut rounds = Vec::new();
    for i in 0..15 {
        std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
        rounds.push(Some(call_req(
            &format!("c{i}"),
            "fs.read",
            serde_json::json!({ "path": format!("note{i}.txt") }),
        )));
    }
    rounds.push(None);
    let agent = Agent::new(Arc::new(round_scripted(rounds)), registry(), cfg);
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-costly-p50-override".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read all the notes", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(out.steps >= 15, "steps={}", out.steps);
    let stored = store
        .list_reflections("s-costly-p50-override", 10)
        .expect("list");
    assert!(
        stored.is_empty(),
        "frozen p50=100 beats the >=15 fallback: no costly reflection: {stored:?}"
    );
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no Reflector call on a non-costly cheap-by-frozen-p50 success"
    );
}

#[test]
fn costly_p50_override_beats_history_p50() {
    let signal = |history_p50: Option<usize>| crate::reflect::TurnSignal {
        finished_cleanly: true,
        tools_executed: 2,
        steps: 11,
        task_p50_steps: history_p50,
        // Wave 4 item 10: costly reasons require verification evidence.
        verification: Some(crate::reflect::VerificationEvidence::CheckerPassed),
        ..Default::default()
    };
    // History p50=10: 11 steps fires without an override.
    assert_eq!(
        crate::reflect::costly_success_reasons(&signal(Some(10))),
        vec![crate::reflect::CostlySuccessReason::StepsOverP50]
    );
    // Override 20 wins over history 10: no fire.
    let mut overridden = signal(Some(10));
    overridden.task_p50_steps = resolve_costly_p50(Some(20), overridden.task_p50_steps);
    assert!(
        crate::reflect::costly_success_reasons(&overridden).is_empty(),
        "override beats history (suppresses)"
    );
    // Override 5 wins over history 100: fires.
    let mut overridden_low = signal(Some(100));
    overridden_low.task_p50_steps = resolve_costly_p50(Some(5), overridden_low.task_p50_steps);
    assert_eq!(
        crate::reflect::costly_success_reasons(&overridden_low),
        vec![crate::reflect::CostlySuccessReason::StepsOverP50],
        "override beats history (fires)"
    );
    // No override: current value untouched (history / fallback).
    assert_eq!(resolve_costly_p50(None, Some(7)), Some(7));
    assert_eq!(resolve_costly_p50(None, None), None);
    assert_eq!(resolve_costly_p50(Some(3), None), Some(3));
}

#[tokio::test]
async fn unverified_episode_writes_no_lesson() {
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = Arc::new(CountingProvider {
        text: "UNVERIFIED-MARKER should not be stored as lesson".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    cfg.explicit_outcome_signal = Some(false);
    let dir = temp_dir("lesson-write-unverified");
    std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
    std::fs::write(dir.join("notes/note.txt"), "body").expect("fixture");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "notes/note.txt" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-unverified".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read the note", &ctx)
        .await
        .expect("turn");
    // The reflector DID run (failure reflection) ...
    let stored = store
        .list_reflections("s-lesson-unverified", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "failure reflection stored: {stored:?}");
    assert!(stored[0].text.contains("UNVERIFIED-MARKER"));
    // ... but no lesson was written from the unverified episode.
    let guard = memory.lock().expect("lock");
    assert!(
        guard
            .lessons_for_scope("notes/note.txt")
            .expect("scope")
            .is_empty(),
        "unverified episodes write no lessons"
    );
    assert!(
        guard
            .lessons_for_scope("anything.rs")
            .expect("scope")
            .is_empty()
    );
}

#[tokio::test]
async fn costly_episode_touching_tests_writes_no_lesson() {
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("lesson-write-test-touch");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.write",
                serde_json::json!({ "path": "tests/widget.rs", "content": "test body" }),
            )),
            Some(call_req("c2", "nope.tool", serde_json::json!({}))),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-test-touch".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the note", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let stored = store
        .list_reflections("s-lesson-test-touch", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
    let guard = memory.lock().expect("lock");
    assert!(
        guard
            .lessons_for_scope("tests/widget.rs")
            .expect("scope")
            .is_empty(),
        "episodes editing test files write no lessons (write gate)"
    );
    assert!(
        guard
            .lessons_for_scope("anything.rs")
            .expect("scope")
            .is_empty()
    );
}

#[tokio::test]
async fn migration_cheap_clean_correct_episode_writes_no_lesson() {
    // Fake repro of the pilot2 `fam-migration-name` zero (cause
    // (c)): a CORRECT, clean, cheap migration episode (read the
    // existing migrations, write the correctly named file, stop
    // — 3 rounds, no tool error) is `verified_success` in the
    // core signal sense but NOT costly (steps < 15 fallback, no
    // recovered error / correction / nudge), so no Reviewer call
    // fires and `write_distilled_lesson` is never reached. Zero
    // lessons here is the pc12 gate working as designed, not a
    // write failure.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("lesson-write-migration-cheap");
    seed_migration_workspace(&dir);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "migrations/0001_initial.sql" }),
            )),
            Some(call_req(
                "c2",
                "fs.write",
                serde_json::json!({
                    "path": "migrations/0003_add_orders_email.sql",
                    "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-migration-cheap".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(out.steps < 15, "cheap episode, steps={}", out.steps);
    // The episode itself was correct: the correctly named
    // migration file landed with the expected content.
    let written = std::fs::read_to_string(dir.join("migrations/0003_add_orders_email.sql"))
        .expect("migration written");
    assert!(written.contains("ADD COLUMN email"), "{written}");
    // ... but no costly trigger fired: no Reviewer call, no
    // reflection, and therefore no distilled lesson anywhere.
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "cheap clean success makes no Reviewer call (pc12)"
    );
    let stored = store
        .list_reflections("s-lesson-migration-cheap", 10)
        .expect("list");
    assert!(
        stored.is_empty(),
        "no reflection on cheap success: {stored:?}"
    );
    let guard = memory.lock().expect("lock");
    assert!(
        guard
            .lessons_for_scope("migrations/0003_add_orders_email.sql")
            .expect("scope")
            .is_empty(),
        "cheap correct migration episode writes no lesson (costly gate)"
    );
    assert!(
        guard
            .lessons_for_scope("anything.rs")
            .expect("scope")
            .is_empty()
    );
}

#[tokio::test]
async fn migration_recovered_error_episode_writes_migration_lesson() {
    // Same migration episode plus one recovered tool error:
    // the costly trigger fires, the distilled lesson lands with
    // scope `migrations/**`, and a probe shaped like the pilot
    // enumeration's (`migrations/pilot-probe.rs`) finds it —
    // reading the in-tree checker does NOT trip the write gate
    // (reads are not mutating touches).
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("lesson-write-migration-costly");
    seed_migration_workspace(&dir);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "migrations/0001_initial.sql" }),
            )),
            Some(call_req(
                "c2",
                "fs.read",
                serde_json::json!({ "path": "tests/check.rs" }),
            )),
            Some(call_req("c3", "nope.tool", serde_json::json!({}))),
            Some(call_req(
                "c4",
                "fs.write",
                serde_json::json!({
                    "path": "migrations/0003_add_orders_email.sql",
                    "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-migration-costly".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let stored = store
        .list_reflections("s-lesson-migration-costly", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
    assert!(
        stored[0].text.contains("COSTLY-DISTILLED"),
        "{}",
        stored[0].text
    );
    let guard = memory.lock().expect("lock");
    let hits = guard
        .lessons_for_scope("migrations/0003_add_orders_email.sql")
        .expect("scope");
    assert_eq!(hits.len(), 1, "one distilled migration lesson: {hits:?}");
    assert_eq!(hits[0].scope_glob, "migrations/**");
    // The pilot enumeration probe shape finds the same lesson.
    let probed = guard
        .lessons_for_scope("migrations/pilot-probe.rs")
        .expect("probe");
    assert_eq!(probed.len(), 1, "enumeration probe finds it: {probed:?}");
}

/// Wave 4 pair-distillation rig: a pooled FAILURE turn (explicit
/// failure signal, fs.edit on an absent anchor) followed by a clean
/// SUCCESS turn writing the migration — same prompt + cwd, so the
/// ExpeL pool completes the pair on turn 2. Returns the memory
/// store after both turns.
async fn run_pair_episode_rig(
    tag: &str,
    with_provider: bool,
) -> Arc<Mutex<primecortex_memory::MemoryStore>> {
    run_pair_episode_rig_verified(tag, with_provider, true).await
}

/// `success_verified` (LEARN-4): whether turn 2 carries an explicit
/// checker pass — only a VERIFIED success turn may pool as success
/// and complete a pair for pair distillation.
async fn run_pair_episode_rig_verified(
    tag: &str,
    with_provider: bool,
    success_verified: bool,
) -> Arc<Mutex<primecortex_memory::MemoryStore>> {
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer: Option<Arc<dyn Provider>> = with_provider.then(|| {
        Arc::new(CountingProvider {
            text: serde_json::json!({
                "rule": "Name the new migration migrations/0003_add_orders_email.sql to \
                         continue the sequence in migrations/ after 0002_add_users.sql.",
                "trigger": "first_touch",
                "scope_hint": "migrations/**",
                "error_hint": null,
            })
            .to_string(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }) as Arc<dyn Provider>
    });
    let dir = temp_dir(tag);
    seed_migration_workspace(&dir);
    let cwd = dir.to_string_lossy().into_owned();
    // Turn 1 (failure): explicit failure signal pools a failure entry.
    let fail_cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: reviewer.clone(),
        profile_store: Some(Arc::clone(&memory)),
        explicit_outcome_signal: Some(false),
        ..AgentConfig::default()
    };
    let fail_agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.edit",
                serde_json::json!({
                    "path": "migrations/0002_add_users.sql",
                    "old_string": "ABSENT-ANCHOR",
                    "new_string": "replacement",
                }),
            )),
            None,
        ])),
        lesson_registry(),
        fail_cfg,
    );
    let fail_ctx = ToolContext {
        cwd: cwd.clone(),
        session_id: "s-pair-failure".into(),
    };
    let mut fail_history = Vec::new();
    fail_agent
        .run_turn(&mut fail_history, MIGRATION_PROMPT, &fail_ctx)
        .await
        .expect("failure turn");
    // Turn 2 (success): clean fs.write pools the success side and
    // completes the pair -> pair distillation fires (provider rig).
    // LEARN-4: the success side carries an explicit checker pass
    // when `success_verified` — an unverified clean turn must not
    // pool as success nor mint a verified pair lesson.
    let ok_cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: reviewer,
        profile_store: Some(Arc::clone(&memory)),
        explicit_outcome_signal: success_verified.then_some(true),
        ..AgentConfig::default()
    };
    let ok_agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.write",
                serde_json::json!({
                    "path": "migrations/0003_add_orders_email.sql",
                    "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                }),
            )),
            None,
        ])),
        lesson_registry(),
        ok_cfg,
    );
    let ok_ctx = ToolContext {
        cwd,
        session_id: "s-pair-success".into(),
    };
    let mut ok_history = Vec::new();
    let out = ok_agent
        .run_turn(&mut ok_history, MIGRATION_PROMPT, &ok_ctx)
        .await
        .expect("success turn");
    assert!(out.finished_cleanly, "{out:?}");
    memory
}

#[tokio::test]
async fn pair_distillation_stores_verified_lesson_from_pair() {
    // Wave 4 item 3b happy path: fake provider returning schema JSON
    // -> lesson stored with verified provenance from the success side.
    let memory = run_pair_episode_rig("pair-distill-happy", true).await;
    let guard = memory.lock().expect("lock");
    let hits = guard
        .lessons_for_scope("migrations/0003_add_orders_email.sql")
        .expect("scope");
    assert_eq!(hits.len(), 1, "one pair-distilled lesson: {hits:?}");
    let lesson = &hits[0];
    assert!(
        lesson.text.contains("migrations/0003_add_orders_email.sql"),
        "{}",
        lesson.text
    );
    assert_eq!(lesson.scope_glob, "migrations/**");
    assert!(lesson.provenance.verified_outcome, "provenance verified");
    assert_eq!(
        lesson.provenance.source_session, "s-pair-success",
        "current turn is the success side"
    );
    assert!(
        !lesson.provenance.trace_ref.is_empty(),
        "trace_ref carries the success pool entry id"
    );
}

#[tokio::test]
async fn pair_distillation_without_provider_is_noop() {
    // Provider absence silently keeps the template-only behaviour:
    // the pair completes but no injectable lesson is stored.
    let memory = run_pair_episode_rig("pair-distill-noprovider", false).await;
    let guard = memory.lock().expect("lock");
    let hits = guard
        .lessons_for_scope("migrations/0003_add_orders_email.sql")
        .expect("scope");
    assert!(
        hits.is_empty(),
        "no pair lesson without a provider: {hits:?}"
    );
}

// LEARN-4: a clean but UNVERIFIED turn (tools ran, no check, no
// explicit outcome) must not pool as ExpeL success and must not
// complete a pair that mints a verified lesson.
#[tokio::test]
async fn pair_distillation_unverified_success_turn_stores_no_lesson() {
    let memory = run_pair_episode_rig_verified("pair-distill-unverified", true, false).await;
    let guard = memory.lock().expect("lock");
    let hits = guard
        .lessons_for_scope("migrations/0003_add_orders_email.sql")
        .expect("scope");
    assert!(
        hits.is_empty(),
        "unverified success side mints no verified pair lesson: {hits:?}"
    );
    let mut q = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    q.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
    let pooled = guard.recall_scored(&q, 10).expect("pool query");
    assert!(
        pooled.is_empty(),
        "unverified turn must not pool as success: {pooled:?}"
    );
}

// LEARN-12: the instrument-editing write gate must see
// shell-mediated edits — a shell.run call whose command touches a
// test/verifier path counts exactly like an edit/write tool call.
#[test]
fn shell_mediated_test_edit_counts_for_write_gate() {
    use primecortex_types::{ContentPart, Message, Role};
    let history = vec![
        Message::user("fix the widget"),
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::ToolCall {
                id: "c1".to_owned(),
                name: "shell.run".to_owned(),
                arguments: serde_json::json!({
                    "command": "sed -i s/old/new/ tests/check_widget.rs"
                }),
            }],
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::ToolCall {
                id: "c2".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({"path": "src/main.rs"}),
            }],
        },
    ];
    let touched = crate::agent::learning::episode_mutating_touched_paths(&history, "/tmp/ws");
    assert!(
        touched.iter().any(|p| p == "tests/check_widget.rs"),
        "shell command path must reach the write gate: {touched:?}"
    );
    assert!(
        touched
            .iter()
            .any(|p| crate::agent::learning::path_is_test_or_verifier(p)),
        "gate predicate trips on the shell-touched test file: {touched:?}"
    );
    assert!(
        !touched.iter().any(|p| p == "src/main.rs"),
        "reads still do not count as episode mutations: {touched:?}"
    );
}

#[tokio::test]
async fn migration_checker_edit_episode_writes_no_lesson() {
    // Cause (b) mechanism, isolated: the SAME costly migration
    // episode writes nothing when a MUTATING call edited the
    // seed's own checker (`tests/check.rs`) — the pc16 write
    // gate refuses (the migration prompt does not explicitly
    // demand test work, so the narrow prompt exception does not
    // apply). A migration episode that never edits the checker
    // (the routine shape, see the recovered-error test above)
    // is not blocked by this gate.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = costly_reviewer();
    let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
    cfg.profile_store = Some(Arc::clone(&memory));
    let dir = temp_dir("lesson-write-migration-checker-edit");
    seed_migration_workspace(&dir);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "migrations/0001_initial.sql" }),
            )),
            Some(call_req("c2", "nope.tool", serde_json::json!({}))),
            Some(call_req(
                "c3",
                "fs.edit",
                serde_json::json!({
                    "path": "tests/check.rs",
                    "old_string": "new migration not counted",
                    "new_string": "new migration counted"
                }),
            )),
            Some(call_req(
                "c4",
                "fs.write",
                serde_json::json!({
                    "path": "migrations/0003_add_orders_email.sql",
                    "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                }),
            )),
            None,
        ])),
        lesson_registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-lesson-migration-checker-edit".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    // The checker edit really happened (mutating touch present)…
    let checker = std::fs::read_to_string(dir.join("tests/check.rs")).expect("checker read");
    assert!(!checker.contains("not counted"), "{checker}");
    // …the costly reflection fired…
    let stored = store
        .list_reflections("s-lesson-migration-checker-edit", 10)
        .expect("list");
    assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
    // …but the write gate refused the lesson.
    let guard = memory.lock().expect("lock");
    assert!(
        guard
            .lessons_for_scope("migrations/0003_add_orders_email.sql")
            .expect("scope")
            .is_empty(),
        "checker-editing episode writes no lesson (write gate)"
    );
    assert!(
        guard
            .lessons_for_scope("anything.rs")
            .expect("scope")
            .is_empty()
    );
}

#[tokio::test]
async fn expel_pool_entry_after_fake_turn() {
    use primecortex_provider::fake::FakeProvider;
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        // Explicit verified-success evidence: a clean text-only
        // turn is only `neutral` (not pooled) without it.
        explicit_outcome_signal: Some(true),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("fixed the race")),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-expel-pool".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "fix the flaky test", &ctx)
        .await
        .expect("turn");
    let guard = memory.lock().expect("lock");
    let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
    let hits = guard.recall_scored(&query, 10).expect("recall pool");
    assert!(
        !hits.is_empty(),
        "finished fake turn must pool a success entry"
    );
    assert!(
        hits[0].entry.text.contains("fixed the race"),
        "pool summary from the turn: {}",
        hits[0].entry.text
    );
    assert!(
        hits[0]
            .entry
            .tags
            .iter()
            .any(|t| t == "expel:tmp-fix-the-flaky-test"),
        "task slug tag: {:?}",
        hits[0].entry.tags
    );
}

#[tokio::test]
async fn state_start_retrieval_injects_without_slug_equality() {
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    {
        let guard = memory.lock().expect("lock");
        primecortex_memory::expel::pool_add_with_signature(
            &guard,
            "unrelated-old-slug",
            "success: STATESTART-MARKER rendering fix verified by widget snapshot tests",
            true,
            &state_sig("tmp", &["src/widget.rs"], "none", &[]),
        )
        .expect("seed pool");
    }
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-state-start".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(
            &mut history,
            "widget rendering broken in src/widget.rs snapshot tests please",
            &ctx,
        )
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].1.contains("STATESTART-MARKER")
            && seen[0].1.contains("Prior episodes in a similar state"),
        "state hit rides in the user suffix at turn start: {}",
        seen[0].1
    );
    assert!(
        !seen[0].0.contains("STATESTART-MARKER"),
        "state hit must not pollute the stable system: {}",
        seen[0].0
    );
    // The seeded slug deliberately differs from the slug this
    // turn computes — retrieval matched on state, not the slug.
    assert_ne!(expel_task_slug(&history, "/tmp"), "unrelated-old-slug");
    let persisted = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !persisted.contains("STATESTART-MARKER"),
        "persisted history stays clean: {persisted}"
    );
}

#[tokio::test]
async fn state_on_error_retrieval_injects_after_first_tool_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct StateErrTool;
    #[async_trait::async_trait]
    impl primecortex_tools::Tool for StateErrTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "state.err".to_owned(),
                description: "fake failing tool".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            Ok(primecortex_types::ToolOutput::error(
                "read failed: No such file or directory (os error 2) \
                 at /srv/deep/widget.rs:17",
            ))
        }
    }
    struct ErrThenTextProvider {
        calls: AtomicUsize,
        captured: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl Provider for ErrThenTextProvider {
        fn slug(&self) -> &str {
            "err-then-text"
        }
        fn default_model(&self) -> &str {
            "err-then-text-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let joined: String = req
                .messages
                .iter()
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(mut g) = self.captured.lock() {
                g.push(joined);
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let mut events = Vec::new();
            if n == 0 {
                events.push(Ok(ProviderEvent::ToolCall(call_req(
                    "e1",
                    "state.err",
                    serde_json::json!({"path": "src/widget.rs"}),
                ))));
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "tool_calls".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            } else {
                events.push(Ok(ProviderEvent::TextDelta("recovered".to_owned())));
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            }
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    // Seed: a not_found lesson (different wording, different
    // slug) and the success half of THIS turn's slug pair, so
    // the post-turn insight propagation path also fires.
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    {
        let guard = memory.lock().expect("lock");
        primecortex_memory::expel::pool_add_with_signature(
            &guard,
            "seeded-old-slug",
            "failure: ONERROR-MARKER the config file was missing; \
             create it before starting anything",
            false,
            &state_sig(
                "tmp",
                &["src/widget.rs"],
                "not_found",
                &["no such file or directory (os error <n>) at <path>"],
            ),
        )
        .expect("seed lesson");
        primecortex_memory::expel::pool_add_with_signature(
            &guard,
            "tmp-please-launch-everything-now",
            // Wave 4 template gate: the path token makes the pair
            // template text pass specificity so the insight persists.
            "success: seeded prior win in src/widget.rs",
            true,
            &state_sig("tmp", &["src/widget.rs"], "none", &[]),
        )
        .expect("seed success");
    }
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(StateErrTool));
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        explicit_outcome_signal: Some(false),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(ErrThenTextProvider {
            calls: AtomicUsize::new(0),
            captured: Arc::clone(&captured),
        }),
        Arc::new(reg),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-state-onerror".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "please launch everything now", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["state.err".to_owned()], "{out:?}");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 2, "two model calls: {seen:?}");
    assert!(
        !seen[0].contains("ONERROR-MARKER"),
        "no error yet at turn start, so no on-error hint: {}",
        seen[0]
    );
    assert!(
        seen[1].contains("ONERROR-MARKER")
            && seen[1].contains("Prior episodes with a similar error"),
        "same-class lesson injected after the first tool error: {}",
        seen[1]
    );
    // The finished turn pooled as failure WITH its state
    // signature (tool-arg path, classified error), and the
    // pair insight inherited the sig tags (no slug tags).
    let guard = memory.lock().expect("lock");
    let mut failure_query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    failure_query.tags = vec![primecortex_memory::expel::POOL_FAILURE_TAG.to_owned()];
    let failures = guard.recall_scored(&failure_query, 10).expect("failures");
    let fresh = failures
        .iter()
        .find(|h| h.entry.text.contains("recovered"))
        .expect("fresh failure pooled");
    assert!(
        fresh.entry.tags.contains(&"sig-repo-tmp".to_owned()),
        "repo sig: {:?}",
        fresh.entry.tags
    );
    assert!(
        fresh
            .entry
            .tags
            .contains(&"sig-path-src-widget-rs".to_owned()),
        "path sig from tool args: {:?}",
        fresh.entry.tags
    );
    assert!(
        fresh
            .entry
            .tags
            .contains(&"sig-err-class-not-found".to_owned()),
        "error class sig: {:?}",
        fresh.entry.tags
    );
    assert!(
        fresh
            .entry
            .tags
            .contains(&"expel:tmp-please-launch-everything-now".to_owned()),
        "slug fallback tag kept: {:?}",
        fresh.entry.tags
    );
    let insights = guard
        .recall("Insight for tmp-please-launch-everything-now", 10)
        .expect("insights");
    let insight = insights
        .iter()
        .find(|e| e.kind == primecortex_types::MemoryKind::Insight)
        .expect("pair insight persisted");
    assert!(
        insight.tags.contains(&"sig-err-class-not-found".to_owned())
            && insight.tags.contains(&"sig-repo-tmp".to_owned()),
        "insight inherits sig tags: {:?}",
        insight.tags
    );
    assert!(
        insight.tags.iter().all(|t| !t.starts_with("expel:")),
        "insight carries no slug tag: {:?}",
        insight.tags
    );
}

#[tokio::test]
async fn state_signature_from_prompt_paths_pooled_after_text_turn() {
    use primecortex_provider::fake::FakeProvider;
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        explicit_outcome_signal: Some(true),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("fixed it")),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-state-prompt-path".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "fix src/widget.rs rendering please", &ctx)
        .await
        .expect("turn");
    let guard = memory.lock().expect("lock");
    let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
    let hits = guard.recall_scored(&query, 10).expect("pool");
    let pooled = hits
        .iter()
        .find(|h| h.entry.text.contains("fixed it"))
        .expect("pooled success");
    assert!(
        pooled.entry.tags.contains(&"sig-repo-tmp".to_owned()),
        "repo sig: {:?}",
        pooled.entry.tags
    );
    assert!(
        pooled
            .entry
            .tags
            .contains(&"sig-path-src-widget-rs".to_owned()),
        "prompt path sig (no tool ran): {:?}",
        pooled.entry.tags
    );
    assert!(
        pooled
            .entry
            .tags
            .iter()
            .all(|t| !t.starts_with("sig-err-class-")),
        "no error class on a clean turn: {:?}",
        pooled.entry.tags
    );
}

#[tokio::test]
async fn curator_prunes_playbook_after_turn_when_refine_needed() {
    use primecortex_provider::fake::FakeProvider;
    let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
    // 41 stored entries -> needs_refine (> PLAYBOOK_MAX_ENTRIES);
    // the harmful>=2 bullet must be pruned by the post-turn
    // curator cycle (deterministic path, no LLM).
    for i in 0..40 {
        let entry = primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Topic".into(),
            bullet: format!("unique bullet number {i}"),
            helpful: 1,
            harmful: 0,
            updated_at: 1_700_000_000,
        };
        primecortex_memory::save_playbook_entry(&store, &entry).expect("seed playbook");
    }
    let bad = primecortex_memory::PlaybookEntry {
        id: String::new(),
        heading: "Topic".into(),
        bullet: "guess fixes blindly".into(),
        helpful: 0,
        harmful: 2,
        updated_at: 1_700_000_000,
    };
    primecortex_memory::save_playbook_entry(&store, &bad).expect("seed harmful");
    let memory = Arc::new(Mutex::new(store));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("done")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-curator".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "tidy the playbook please", &ctx)
        .await
        .expect("turn");
    let guard = memory.lock().expect("lock");
    let entries = primecortex_memory::load_playbook(&guard).expect("load playbook");
    assert!(
        entries.iter().all(|e| e.bullet != "guess fixes blindly"),
        "harmful>=2 bullet must be pruned by the curator: {entries:?}"
    );
    assert!(
        entries.len() < 42,
        "curator merged/pruned instead of growing blindly: {} entries",
        entries.len()
    );
}

#[tokio::test]
async fn profile_facts_from_turn1_persist_and_turn2_dedupes() {
    // Turn 1: the fake Reviewer returns one fact + one preference
    // as JSON (for BOTH the reflector and the extractor — the
    // reflection text is irrelevant here, the parsed facts are
    // what must land in the memory store). Turn 2 returns the
    // same JSON again: persist must dedupe (no duplicate rows).
    let memory = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = Arc::new(CountingProvider {
        text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9},\
               {\"kind\":\"preference\",\"text\":\"Antworten auf Deutsch\",\"importance\":7}]"
            .to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        profile_nudge_interval: 0, // every turn (default is the Hermes nudge)
        reflector_provider: Some(reviewer.clone() as Arc<dyn Provider>),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-profile-e2e".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(
            &mut history,
            "Host A betreibt Stack B und antworte auf Deutsch",
            &ctx,
        )
        .await
        .expect("turn 1");
    let hits: Vec<_> = memory
        .lock()
        .expect("lock")
        .recall("", 10)
        .expect("recall")
        .into_iter()
        .filter(|e| e.tags.iter().any(|t| t == crate::profile::PROFILE_TAG))
        .collect();
    assert_eq!(hits.len(), 2, "both facts persisted: {hits:?}");
    let fact = hits
        .iter()
        .find(|e| e.text.contains("Host A"))
        .expect("fact row");
    assert_eq!(fact.kind, primecortex_types::MemoryKind::Fact);
    assert_eq!(fact.importance, Some(9));
    assert!(
        fact.tags.iter().any(|t| t == "profile"),
        "profile tag expected: {:?}",
        fact.tags
    );
    let pref = hits
        .iter()
        .find(|e| e.text.contains("Deutsch"))
        .expect("preference row");
    assert_eq!(pref.kind, primecortex_types::MemoryKind::Preference);
    assert_eq!(pref.importance, Some(7));

    // Turn 2 with no new mention: same extractor reply again —
    // persist must skip both (dedup), store stays at 2 rows.
    agent
        .run_turn(&mut history, "und sonst so?", &ctx)
        .await
        .expect("turn 2");
    assert_eq!(
        profile_row_count(&memory),
        2,
        "turn 2 must not duplicate profile facts"
    );
    assert!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "extractor ran on both turns (via the Reviewer provider)"
    );
}

#[tokio::test]
async fn profile_extraction_without_provider_writes_nothing() {
    // No-network guarantee (fake mode): profile_store set but NO
    // reflector_provider -> no model call, no profile facts
    // persisted (the ExpeL pool row written by the same turn is
    // a separate learning surface), turn still succeeds. Also:
    // with the deterministic fake as Reviewer its non-JSON
    // reply parses to zero facts.
    let memory = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        reflector_provider: None,
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-profile-off".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly);
    assert_eq!(
        profile_row_count(&memory),
        0,
        "no provider -> no extraction"
    );

    // Fake-Reviewer variant: provider present but deterministic
    // non-JSON text -> parse empty -> nothing persisted.
    let memory2 = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory2"),
    ));
    let cfg2 = AgentConfig {
        profile_store: Some(Arc::clone(&memory2)),
        reflector_provider: Some(Arc::new(FakeProvider::text_only(
            "review the turn; repeat what worked.",
        ))),
        ..AgentConfig::default()
    };
    let agent2 = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg2);
    let mut history2 = Vec::new();
    agent2
        .run_turn(&mut history2, "Host A betreibt Stack B", &ctx)
        .await
        .expect("turn 2");
    assert_eq!(
        profile_row_count(&memory2),
        0,
        "fake non-JSON reply must persist nothing"
    );
}

#[tokio::test]
async fn profile_nudge_defers_success_until_interval_failure_turns_rate_limited() {
    // Hermes nudge: with interval 3, successful turns 1-2 skip
    // extraction (no Reviewer call), turn 3 extracts. LEARN-14:
    // failure turns are rate-limited by the same interval — a
    // single failure turn at interval 10 extracts nothing.
    let memory = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = Arc::new(CountingProvider {
        text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9}]"
            .to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        profile_nudge_interval: 3,
        reflector_provider: Some(reviewer.clone() as Arc<dyn Provider>),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-profile-nudge".into(),
    };
    let mut history = Vec::new();
    for turn in 1..=2 {
        agent
            .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
            .await
            .expect("turn");
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "success turn {turn} is before the nudge boundary"
        );
        assert_eq!(profile_row_count(&memory), 0, "nothing extracted yet");
    }
    agent
        .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
        .await
        .expect("turn 3");
    assert_eq!(
        reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "turn 3 hits the nudge boundary (one extraction call)"
    );
    assert_eq!(profile_row_count(&memory), 1, "fact persisted at boundary");

    // Failure turn is rate-limited too (LEARN-14): at interval 10
    // a single steps-exhausted turn must NOT extract.
    // exhaust the step budget via a looping tool provider.
    let memory_f = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory f"),
    ));
    let reviewer_f = Arc::new(CountingProvider {
        text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9}]"
            .to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let guardrails = crate::guardrails::Guardrails {
        max_steps: 1,
        ..Default::default()
    };
    let cfg_f = AgentConfig {
        profile_store: Some(Arc::clone(&memory_f)),
        profile_nudge_interval: 10,
        reflector_provider: Some(reviewer_f.clone() as Arc<dyn Provider>),
        guardrails,
        ..AgentConfig::default()
    };
    // FakeProvider with a tool call loops until steps exhaust.
    let mut fake = FakeProvider::text_only("ok");
    fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
        id: "c1".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({ "path": "note.txt" }),
    }];
    let agent_f = Agent::new(Arc::new(fake), registry(), cfg_f);
    let mut history_f = Vec::new();
    let out = agent_f
        .run_turn(&mut history_f, "Host A betreibt Stack B", &ctx)
        .await
        .expect("failure turn");
    assert!(!out.finished_cleanly, "steps exhausted => failure outcome");
    assert_eq!(
        reviewer_f.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "failure turn inside the interval must not extract (rate-limited)"
    );
    assert_eq!(profile_row_count(&memory_f), 0);
}

// --- harness profiles + loop guard + quiet stop (Welle 4) ---
