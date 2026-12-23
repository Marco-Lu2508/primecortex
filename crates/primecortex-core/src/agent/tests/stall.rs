//! Agent tests: stall.

use async_trait::async_trait;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtins::ReadFileTool;
use std::sync::Mutex;

use primecortex_tools::{ToolContext, ToolRegistry};
use tokio_util::sync::CancellationToken;

use super::super::*;

use super::super::guards::*;
use super::common::*;

#[derive(Default)]
pub(super) struct LoopRecorder {
    pub(super) nudges: Mutex<Vec<(String, usize)>>,
    pub(super) quiet_stops: Mutex<usize>,
}

impl TurnObserver for LoopRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
    fn on_loop_guard(&self, tool: &str, count: usize) {
        self.nudges
            .lock()
            .expect("recorder lock")
            .push((tool.to_owned(), count));
    }
    fn on_quiet_stop(&self) {
        *self.quiet_stops.lock().expect("recorder lock") += 1;
    }
}

/// Provider that calls fs.read with a DIFFERENT path per round,
/// then finishes with text: varying arguments must never trip
/// the loop guard.
pub(super) struct VaryingArgsProvider(pub(super) std::sync::atomic::AtomicUsize);

#[async_trait]
impl Provider for VaryingArgsProvider {
    fn slug(&self) -> &str {
        "varying"
    }
    fn default_model(&self) -> &str {
        "varying-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let round = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut events = Vec::new();
        if round < 3 {
            events.push(Ok(ProviderEvent::ToolCall(
                primecortex_provider::ToolCallRequest {
                    id: format!("c{round}"),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({ "path": format!("note{round}.txt") }),
                },
            )));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("all read".to_owned())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Scripted provider for stall tests (Masterplan 2.6): replays
/// one batch of tool calls per round from a fixed script, then
/// finishes with plain text when the script is exhausted.
pub(super) struct StallScriptProvider {
    pub(super) rounds:
        Mutex<std::collections::VecDeque<Vec<primecortex_provider::ToolCallRequest>>>,
}

impl StallScriptProvider {
    fn new(rounds: Vec<Vec<primecortex_provider::ToolCallRequest>>) -> Self {
        Self {
            rounds: Mutex::new(rounds.into()),
        }
    }
}

#[async_trait]
impl Provider for StallScriptProvider {
    fn slug(&self) -> &str {
        "stall-script"
    }
    fn default_model(&self) -> &str {
        "stall-script-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let calls = self.rounds.lock().expect("script lock").pop_front();
        let mut events = Vec::new();
        match calls {
            Some(calls) => {
                for call in calls {
                    events.push(Ok(ProviderEvent::ToolCall(call)));
                }
            }
            None => events.push(Ok(ProviderEvent::TextDelta("finished".to_owned()))),
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[derive(Default)]
pub(super) struct StallRecorder {
    pub(super) stalls: Mutex<Vec<(String, bool)>>,
    pub(super) shadow_stalls: Mutex<Vec<(String, bool)>>,
}

impl TurnObserver for StallRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
    fn on_stall_detected(&self, reason: &str, aborted: bool) {
        self.stalls
            .lock()
            .expect("stall recorder lock")
            .push((reason.to_owned(), aborted));
    }
    fn on_stall_shadow(&self, reason: &str, would_abort: bool) {
        self.shadow_stalls
            .lock()
            .expect("stall shadow recorder lock")
            .push((reason.to_owned(), would_abort));
    }
}

pub(super) fn read_write_registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(ReadFileTool));
    r.register(Arc::new(primecortex_tools::builtins::WriteFileTool));
    Arc::new(r)
}

#[tokio::test]
async fn loop_guard_nudges_at_three_and_aborts_at_five() {
    // FakeProvider replays the SAME fs.read call on every round.
    let dir = temp_dir("loop-guard");
    std::fs::write(dir.join("note.txt"), "loop body").expect("fixture");
    let mut fake = FakeProvider::text_only("trying");
    fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
        id: "c1".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({ "path": "note.txt" }),
    }];
    let observer = Arc::new(LoopRecorder::default());
    let agent = Agent::new(Arc::new(fake), registry(), AgentConfig::default())
        .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-loop".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn aborts as an honest outcome, not Err/panic");
    assert!(out.loop_guard_stopped, "{out:?}");
    assert!(!out.finished_cleanly);
    assert!(!out.quiet_stop);
    assert_eq!(out.stop_reason(), "loop_guard");
    assert!(
        out.text.contains("[loop-guard] aborting turn"),
        "outcome text carries the honest abort: {}",
        out.text
    );
    // Executed: calls 1-2 only. Nudged (3-4) and aborted (5) never ran.
    assert_eq!(
        out.tools_run,
        vec!["fs.read".to_owned(), "fs.read".to_owned()]
    );
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(
        joined.contains("Repetition detected — try a different approach"),
        "nudge text must reach the model: {joined}"
    );
    assert!(joined.contains("[loop-guard] aborting turn"), "{joined}");
    assert_eq!(
        joined.matches("loop body").count(),
        2,
        "tool body seen only from the two executed calls"
    );
    let nudges = observer.nudges.lock().expect("recorder lock").clone();
    assert_eq!(
        nudges,
        vec![
            ("fs.read".to_owned(), 3),
            ("fs.read".to_owned(), 4),
            ("fs.read".to_owned(), 5),
        ],
        "observer sees nudge at 3/4 and abort at 5"
    );
}

#[tokio::test]
async fn loop_guard_ignores_varying_arguments() {
    let dir = temp_dir("loop-varying");
    for i in 0..3 {
        std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
    }
    let agent = Agent::new(
        Arc::new(VaryingArgsProvider(std::sync::atomic::AtomicUsize::new(0))),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-varying".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read them all", &ctx)
        .await
        .expect("turn");
    assert!(!out.loop_guard_stopped);
    assert!(out.finished_cleanly, "{out:?}");
    assert!(!out.quiet_stop);
    assert_eq!(out.tools_run.len(), 3);
}

#[tokio::test]
async fn stall_nudge_then_abort_on_rotating_reads_without_progress() {
    // Two genuinely new reads (progress), then rotating reads of
    // the SAME two files with a varying NON-RANGE marker
    // argument: no new information (same target, same content,
    // no range), never an identical call (loop guard stays
    // silent). K=6 such steps -> ONE replan nudge in a tool
    // result; K more -> honest stall abort. (Varying an actual
    // offset/range is chunked-read progress since the
    // range-inclusive signature — see the chunked test below.)
    let dir = temp_dir("stall-rotating-reads");
    std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
    std::fs::write(dir.join("b.txt"), "body b").expect("fixture b");
    let read_round = |idx: usize, path: &str, round: usize| {
        vec![primecortex_provider::ToolCallRequest {
            id: format!("c{idx}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": path, "round": round }),
        }]
    };
    let mut rounds = vec![read_round(0, "a.txt", 0), read_round(1, "b.txt", 0)];
    for i in 0..6 {
        rounds.push(read_round(2 + i * 2, "a.txt", i + 1));
        rounds.push(read_round(3 + i * 2, "b.txt", i + 1));
    }
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-reads".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read everything", &ctx)
        .await
        .expect("stall abort is an honest outcome, not Err/panic");
    assert!(out.stall_aborted, "{out:?}");
    assert!(
        !out.stall_would_nudge && !out.stall_would_abort,
        "active mode reports real nudges/aborts, never would-facts: {out:?}"
    );
    assert!(
        !out.loop_guard_stopped,
        "loop guard must stay silent: {out:?}"
    );
    assert!(!out.finished_cleanly);
    assert!(!out.cancelled);
    assert_eq!(out.stop_reason(), "stall_aborted");
    assert_eq!(
        out.steps, 14,
        "2 progress + 6 stall + 6 aborted-after-nudge"
    );
    assert_eq!(out.tools_run.len(), 14);
    assert!(
        out.text.contains("[stall-detection] aborting turn"),
        "outcome text carries the honest abort: {}",
        out.text
    );
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert_eq!(
        joined.matches("[stall-detection] replan nudge").count(),
        1,
        "exactly one replan nudge reaches the model: {joined}"
    );
    assert_eq!(joined.matches("[stall-detection] aborting turn").count(), 1);
    let stalls = observer.stalls.lock().expect("recorder lock").clone();
    assert_eq!(
        stalls,
        vec![
            ("no_progress_steps".to_owned(), false),
            ("no_progress_steps".to_owned(), true),
        ],
        "observer sees nudge, then abort"
    );
}

#[tokio::test]
async fn stall_never_fires_on_productive_edits_with_new_diff() {
    // Eight writes to the SAME file, each with new content (new
    // effect signature / new diff): every step is progress, so
    // neither the stall nudge nor the abort may ever fire, even
    // though the step count exceeds STALL_NO_PROGRESS_STEPS.
    let dir = temp_dir("stall-productive-edits");
    std::fs::write(dir.join("note.txt"), "version-0").expect("fixture");
    let mut rounds = Vec::new();
    for i in 1..=8 {
        rounds.push(vec![primecortex_provider::ToolCallRequest {
            id: format!("w{i}"),
            name: "fs.write".to_owned(),
            arguments: serde_json::json!({
                "path": "note.txt",
                "content": format!("version-{i}"),
            }),
        }]);
    }
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        read_write_registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-productive".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "keep updating the note", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(!out.stall_aborted);
    assert!(!out.stall_would_nudge && !out.stall_would_abort);
    assert!(!out.loop_guard_stopped);
    assert_eq!(out.stop_reason(), "end_turn");
    assert_eq!(out.tools_run.len(), 8);
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).expect("final content"),
        "version-8"
    );
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(
        !joined.contains("[stall-detection]"),
        "no stall text on a productive turn: {joined}"
    );
    assert!(
        observer.stalls.lock().expect("recorder lock").is_empty(),
        "no stall events on a productive turn"
    );
}

#[tokio::test]
async fn stall_shadow_mode_records_would_facts_and_lets_turn_finish() {
    // Same rotating-reads shape as the active test (2 progress
    // reads + 12 no-progress reads, non-range round marker),
    // but in shadow mode: the would-nudge and would-abort are
    // recorded as facts, NO nudge text reaches the model, the
    // turn is not aborted, and it finishes cleanly when the
    // script runs out — a would_abort on a finished turn is
    // exactly a measured false abort (Opus Runde 3).
    let dir = temp_dir("stall-shadow-rotating-reads");
    std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
    std::fs::write(dir.join("b.txt"), "body b").expect("fixture b");
    let read_round = |idx: usize, path: &str, round: usize| {
        vec![primecortex_provider::ToolCallRequest {
            id: format!("c{idx}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": path, "round": round }),
        }]
    };
    let mut rounds = vec![read_round(0, "a.txt", 0), read_round(1, "b.txt", 0)];
    for i in 0..6 {
        rounds.push(read_round(2 + i * 2, "a.txt", i + 1));
        rounds.push(read_round(3 + i * 2, "b.txt", i + 1));
    }
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone())
    .with_stall_shadow(true);
    assert!(agent.stall_shadow());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-shadow".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read everything", &ctx)
        .await
        .expect("shadow mode never aborts the turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(!out.stall_aborted, "shadow must not abort: {out:?}");
    assert!(!out.loop_guard_stopped, "{out:?}");
    assert_eq!(out.stop_reason(), "end_turn");
    assert!(
        out.stall_would_nudge && out.stall_would_abort,
        "both would-facts recorded: {out:?}"
    );
    assert_eq!(out.tools_run.len(), 14, "every scripted read ran");
    assert!(out.text.contains("finished"), "{}", out.text);
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(
        !joined.contains("[stall-detection]"),
        "shadow mode never shows stall text to the model: {joined}"
    );
    assert!(
        observer.stalls.lock().expect("recorder lock").is_empty(),
        "active-mode stall events never fire in shadow"
    );
    let shadow = observer
        .shadow_stalls
        .lock()
        .expect("shadow recorder lock")
        .clone();
    assert_eq!(
        shadow,
        vec![
            ("no_progress_steps".to_owned(), false),
            ("no_progress_steps".to_owned(), true),
        ],
        "observer sees would-nudge, then would-abort"
    );
}

#[tokio::test]
async fn stall_chunked_reads_with_distinct_ranges_never_trigger() {
    // Chunked reads (Opus Runde 3): the SAME path read with a
    // different offset each step is new-slice progress, not a
    // stall — even though the real fs.read tool ignores the
    // offset and returns identical bytes every time. Run in
    // shadow mode so any trigger would surface as would-facts.
    let dir = temp_dir("stall-chunked-reads");
    std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
    let mut rounds = Vec::new();
    for i in 0..8 {
        rounds.push(vec![primecortex_provider::ToolCallRequest {
            id: format!("c{i}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "a.txt", "offset": i }),
        }]);
    }
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone())
    .with_stall_shadow(true);
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-chunked".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the file in chunks", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(out.tools_run.len(), 8);
    assert!(
        !out.stall_would_nudge && !out.stall_would_abort,
        "chunked reads are progress, never a stall: {out:?}"
    );
    assert!(observer.stalls.lock().expect("recorder lock").is_empty());
    assert!(
        observer
            .shadow_stalls
            .lock()
            .expect("shadow recorder lock")
            .is_empty(),
        "no shadow stall facts on chunked reads"
    );
}

#[tokio::test]
async fn stall_fires_on_thrice_identical_errors_then_aborts() {
    // Reads of a missing file with varying offset arguments:
    // the tool error is identical after normalization, while no
    // call is identical (loop guard stays silent). The 3rd
    // identical error declares the first stall (replan nudge);
    // the next streak of 3 aborts as stall_aborted.
    let dir = temp_dir("stall-identical-errors");
    let mut rounds = Vec::new();
    for i in 0..6 {
        rounds.push(vec![primecortex_provider::ToolCallRequest {
            id: format!("e{i}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "missing.txt", "offset": i }),
        }]);
    }
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-errors".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read the missing file", &ctx)
        .await
        .expect("stall abort is an honest outcome");
    assert!(out.stall_aborted, "{out:?}");
    assert!(
        !out.stall_would_nudge && !out.stall_would_abort,
        "active mode reports real nudges/aborts, never would-facts: {out:?}"
    );
    assert!(
        !out.loop_guard_stopped,
        "loop guard must stay silent: {out:?}"
    );
    assert!(!out.finished_cleanly);
    assert_eq!(out.stop_reason(), "stall_aborted");
    assert_eq!(out.steps, 6, "3 identical errors (nudge) + 3 more (abort)");
    assert_eq!(out.tools_run.len(), 6);
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert_eq!(joined.matches("[stall-detection] replan nudge").count(), 1);
    assert!(
        joined.contains("the same error occurred 3 times"),
        "nudge names the repeated error: {joined}"
    );
    let stalls = observer.stalls.lock().expect("recorder lock").clone();
    assert_eq!(
        stalls,
        vec![
            ("repeated_error".to_owned(), false),
            ("repeated_error".to_owned(), true),
        ]
    );
}

#[tokio::test]
async fn stall_cancel_path_is_unchanged() {
    // A pre-cancelled token must still report plain `cancelled`
    // before any model/tool step: the stall machinery never
    // engages (no stall label, no stall text, no tools run).
    let dir = temp_dir("stall-cancelled");
    std::fs::write(dir.join("a.txt"), "body a").expect("fixture");
    let rounds = vec![vec![primecortex_provider::ToolCallRequest {
        id: "c0".to_owned(),
        name: "fs.read".to_owned(),
        arguments: serde_json::json!({ "path": "a.txt" }),
    }]];
    let observer = Arc::new(StallRecorder::default());
    let agent = Agent::new(
        Arc::new(StallScriptProvider::new(rounds)),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-stall-cancel".into(),
    };
    let token = CancellationToken::new();
    token.cancel();
    let mut history = Vec::new();
    let out = agent
        .run_turn_cancellable(&mut history, "read it", &ctx, token)
        .await
        .expect("turn");
    assert!(out.cancelled, "{out:?}");
    assert!(!out.stall_aborted);
    assert!(!out.finished_cleanly);
    assert_eq!(out.stop_reason(), "cancelled");
    assert!(out.tools_run.is_empty());
    assert_eq!(history.len(), 1, "only the user message was recorded");
    assert!(
        observer.stalls.lock().expect("recorder lock").is_empty(),
        "no stall events on the cancel path"
    );
}

#[test]
fn stall_tracker_empty_diff_and_loop_guard_texts_are_not_progress() {
    // Pure tracker rules: an explicitly empty diff is no
    // progress, and loop-guard nudge errors never feed the
    // identical-error streak (the loop guard owns them).
    let mut tracker = StallTracker::new();
    let edit = ToolCall {
        id: "c1".to_owned(),
        name: "fs.edit".to_owned(),
        arguments: serde_json::json!({ "path": "src/main.rs", "old_string": "x", "new_string": "y" }),
    };
    tracker.begin_step();
    tracker.note_call(
        &edit,
        &serde_json::json!({ "path": "src/main.rs", "diff": "" }),
        false,
        true,
        true,
        "/tmp/ws",
    );
    assert_eq!(tracker.finish_step(), StallVerdict::Continue);
    for _ in 0..2 {
        tracker.begin_step();
        tracker.note_call(
            &edit,
            &serde_json::json!({ "error": loop_guard_nudge_text("fs.edit", 3) }),
            true,
            false,
            true,
            "/tmp/ws",
        );
        assert_eq!(tracker.finish_step(), StallVerdict::Continue);
    }
    // A real new effect resets the window again.
    tracker.begin_step();
    tracker.note_call(
        &edit,
        &serde_json::json!({ "path": "src/main.rs", "replacements": 1 }),
        false,
        true,
        true,
        "/tmp/ws",
    );
    assert_eq!(tracker.finish_step(), StallVerdict::Progress);
}

#[test]
fn stall_tracker_range_inclusive_signature_and_long_tool_exemption() {
    // Range-inclusive signature: same path + same content +
    // a NEW offset each step is progress (chunked reads);
    // repeating the same offset is not.
    let mut tracker = StallTracker::new();
    let content = serde_json::json!({ "path": "a.txt", "content": "body" });
    for offset in 0..8 {
        let call = ToolCall {
            id: format!("c{offset}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "a.txt", "offset": offset }),
        };
        tracker.begin_step();
        tracker.note_call(&call, &content, false, true, false, "/tmp/ws");
        assert_eq!(
            tracker.finish_step(),
            StallVerdict::Progress,
            "offset {offset} is a new slice"
        );
    }
    let repeat = ToolCall {
        id: "c8".to_owned(),
        name: "fs.read".to_owned(),
        arguments: serde_json::json!({ "path": "a.txt", "offset": 7 }),
    };
    tracker.begin_step();
    tracker.note_call(&repeat, &content, false, true, false, "/tmp/ws");
    assert_eq!(
        tracker.finish_step(),
        StallVerdict::Continue,
        "same range, same content: no progress"
    );

    // Long-tool exemption: rotating no-progress reads whose
    // dispatch took 61s (polling a long-running tool) never
    // accumulate toward a stall, however many steps pass.
    let mut polling = StallTracker::new();
    let long = std::time::Duration::from_secs(61);
    for i in 0..10 {
        let (path, body) = if i % 2 == 0 {
            ("a.txt", "body a")
        } else {
            ("b.txt", "body b")
        };
        let call = ToolCall {
            id: format!("p{i}"),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": path, "round": i }),
        };
        polling.begin_step();
        polling.note_call_timed(
            &call,
            &serde_json::json!({ "path": path, "content": body }),
            false,
            true,
            false,
            "/tmp/ws",
            long,
        );
        let verdict = polling.finish_step();
        assert!(
            matches!(verdict, StallVerdict::Progress | StallVerdict::Continue),
            "step {i}: long-tool steps never nudge/abort, got {verdict:?}"
        );
    }
}

/// Watching a page is work: the same look at live state may come again
/// and again, as long as something changes there now and then.
#[test]
fn live_state_that_changes_starts_the_count_over() {
    let look = ToolCall {
        id: "c".into(),
        name: "browser.cua".into(),
        arguments: serde_json::json!({ "actions": [{ "type": "get_state" }] }),
    };
    let sig = tool_call_signature(&look.name, &look.arguments);
    let mut tracker = StallTracker::new();
    let see = |tracker: &mut StallTracker, page: &str| {
        tracker.begin_step();
        tracker.note_live();
        let page = serde_json::json!({ "state": page });
        tracker.note_call(&look, &page, false, true, false, "/w");
        tracker.finish_step()
    };
    see(&mut tracker, "their move");
    assert!(!tracker.saw_change(&sig), "nothing to compare with yet");
    // The opponent thinks for longer than other tools may stand still.
    for _ in 0..STALL_LIVE_STEPS - 1 {
        assert!(matches!(
            see(&mut tracker, "their move"),
            StallVerdict::Continue
        ));
        assert!(!tracker.saw_change(&sig));
    }
    assert!(matches!(
        see(&mut tracker, "my move"),
        StallVerdict::Progress
    ));
    assert!(tracker.saw_change(&sig));
    assert!(!tracker.saw_change(&sig), "one change counts once");
    // Nothing moves any more: it still ends.
    let mut verdict = StallVerdict::Continue;
    for _ in 0..2 * STALL_LIVE_STEPS {
        verdict = see(&mut tracker, "my move");
    }
    assert!(matches!(verdict, StallVerdict::Abort { .. }));
}
