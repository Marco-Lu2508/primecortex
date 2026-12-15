//! Agent tests: subtraj.

use crate::Guardrails;
use crate::hooks::HookPipeline;
use async_trait::async_trait;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtins::ReadFileTool;
use std::sync::Mutex;

use super::super::*;

use super::super::{
    dynamic_context::*, guards::*, learning::*, lessons::inject::*, lessons::signatures::*,
    lessons::subtraj::*, outcome::*,
};
use super::common::*;

/// Fake check tool: reads a marker file's state from the
/// workspace — `subtraj/state.txt` holds `fail` (exit 1) or
/// `pass` (exit 0). Mirrors the `shell.run` envelope
/// (`ToolOutput::ok` with a numeric `exit_code`) without any
/// real subprocess or approval gate.
pub(super) struct FakeSubtrajCheckTool;

#[async_trait::async_trait]
impl primecortex_tools::Tool for FakeSubtrajCheckTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "shell.run".to_owned(),
            description: "fake check (subtraj rig)".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        }
    }
    async fn run(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        let path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("subtraj/state.txt");
        let state = std::fs::read_to_string(std::path::Path::new(&ctx.cwd).join(path))
            .unwrap_or_else(|_| "missing".to_owned());
        let (code, stdout) = if state.trim() == "pass" {
            (0, "check passed: subtraj state ok".to_owned())
        } else {
            (1, "check failed: subtraj state broken".to_owned())
        };
        Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
            "command": "cargo test subtraj",
            "exit_code": code,
            "timed_out": false,
            "stdout": stdout,
            "stderr": "",
        })))
    }
}

pub(super) fn subtraj_registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(FakeSubtrajCheckTool));
    r.register(Arc::new(primecortex_tools::builtins::WriteFileTool));
    r.register(Arc::new(ReadFileTool));
    Arc::new(r)
}

pub(super) fn subtraj_cfg(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> AgentConfig {
    AgentConfig {
        profile_store: Some(Arc::clone(memory)),
        // Whole episode is caller-verified FAILURE: the
        // sub-pass must still mine, and must NOT flip the
        // episode's outcome (no success pooling).
        explicit_outcome_signal: Some(false),
        ..AgentConfig::default()
    }
}

pub(super) fn subtraj_lessons(
    memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
) -> Vec<primecortex_memory::Lesson> {
    let guard = memory.lock().expect("lock");
    guard
        .lessons_for_scope("subtraj/state.txt")
        .expect("scope query")
        .into_iter()
        .filter(|l| l.provenance.sub_trajectory)
        .collect()
}

pub(super) fn subtraj_dir(tag: &str, state: &str) -> std::path::PathBuf {
    let dir = temp_dir(tag);
    std::fs::create_dir_all(dir.join("subtraj")).expect("fixture dirs");
    std::fs::write(dir.join("subtraj/state.txt"), state).expect("fixture state");
    dir
}

#[tokio::test]
async fn subtraj_fail_fix_pass_writes_narrow_lesson() {
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = subtraj_dir("pc27-fail-fix-pass", "fail");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "shell.run",
                serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
            )),
            Some(call_req(
                "c2",
                "fs.write",
                serde_json::json!({ "path": "subtraj/state.txt", "content": "pass" }),
            )),
            Some(call_req(
                "c3",
                "shell.run",
                serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
            )),
            None,
        ])),
        subtraj_registry(),
        subtraj_cfg(&memory),
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-subtraj-fix".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "fix the subtraj check", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let lessons = subtraj_lessons(&memory);
    assert_eq!(lessons.len(), 1, "exactly one sub-lesson: {lessons:?}");
    let lesson = &lessons[0];
    assert_eq!(
        lesson.trigger,
        primecortex_memory::LessonTrigger::OnFailure,
        "narrow on_failure trigger"
    );
    assert_eq!(lesson.scope_glob, "subtraj/**", "scope from affected path");
    assert_eq!(
        lesson.error_signature.as_deref(),
        Some(
            "{\"command\":\"cargo test subtraj\",\"exit_code\":<n>,\"stderr\":\"\",\
             \"stdout\":\"check failed subtraj state broken\",\"timed_out\":false}"
        ),
        "pc12-normalized signature of the first failure (its \
         tool_content_error_text: compact-JSON payload, first line)"
    );
    assert!(
        lesson.text.contains("fs.write subtraj/state.txt"),
        "excerpt of the changing call: {}",
        lesson.text
    );
    assert!(
        lesson.text.chars().count() <= SUB_TRAJECTORY_EXCERPT_CHAR_CAP,
        "excerpt capped at 600: {}",
        lesson.text.chars().count()
    );
    assert!(
        !lesson.provenance.verified_outcome,
        "whole-episode gate unchanged: episode failed, no upgrade"
    );
    assert!(lesson.provenance.sub_trajectory);
    assert_eq!(lesson.provenance.source_session, "s-subtraj-fix");
    // No success pooling from the sub-pass: the episode still
    // pools as FAILURE only, and the overall outcome stands.
    assert_eq!(
        pool_count(&memory, primecortex_memory::expel::POOL_FAILURE_TAG),
        1,
        "episode pools as failure (unchanged)"
    );
    assert_eq!(
        pool_count(&memory, primecortex_memory::expel::POOL_SUCCESS_TAG),
        0,
        "no success pooling from a sub-pass"
    );
}

#[tokio::test]
async fn subtraj_without_followup_pass_writes_nothing() {
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = subtraj_dir("pc27-no-pass", "fail");
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "shell.run",
                serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
            )),
            Some(call_req(
                "c2",
                "fs.write",
                serde_json::json!({ "path": "subtraj/state.txt", "content": "still-broken" }),
            )),
            Some(call_req(
                "c3",
                "shell.run",
                serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
            )),
            None,
        ])),
        subtraj_registry(),
        subtraj_cfg(&memory),
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-subtraj-nopass".into(),
    };
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "attempt the subtraj fix", &ctx)
        .await
        .expect("turn");
    assert!(
        subtraj_lessons(&memory).is_empty(),
        "no follow-up pass -> no sub-lesson (hard gate)"
    );
}

#[tokio::test]
async fn subtraj_pass_without_change_writes_nothing() {
    // Fail → (read only, no change) → pass: a pure re-run is
    // not a fix; the segment must contain a changing call.
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = subtraj_dir("pc27-pass-no-change", "fail");
    struct FlakyCheck;
    #[async_trait::async_trait]
    impl primecortex_tools::Tool for FlakyCheck {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "shell.run".to_owned(),
                description: "flaky fake check".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            let attempt = arguments
                .get("attempt")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let code = if attempt == 0 { 1 } else { 0 };
            Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
                "command": "cargo test flaky",
                "exit_code": code,
                "timed_out": false,
                "stdout": if code == 0 { "ok now" } else { "flaky failed" },
                "stderr": "",
            })))
        }
    }
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(FlakyCheck));
    reg.register(Arc::new(ReadFileTool));
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "shell.run",
                serde_json::json!({ "command": "cargo test flaky", "attempt": 0 }),
            )),
            Some(call_req(
                "c2",
                "fs.read",
                serde_json::json!({ "path": "subtraj/state.txt" }),
            )),
            Some(call_req(
                "c3",
                "shell.run",
                serde_json::json!({ "command": "cargo test flaky", "attempt": 1 }),
            )),
            None,
        ])),
        Arc::new(reg),
        subtraj_cfg(&memory),
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-subtraj-nochange".into(),
    };
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "rerun the flaky check", &ctx)
        .await
        .expect("turn");
    assert!(
        subtraj_lessons(&memory).is_empty(),
        "pass without a changing call -> no sub-lesson"
    );
}

#[test]
fn subtraj_coverage_floor_fires_only_at_five_attempts_with_zero() {
    assert!(!subtraj_coverage_note(4, 0, 0), "below the floor");
    assert!(subtraj_coverage_note(5, 0, 0), "at the floor, empty family");
    assert!(!subtraj_coverage_note(5, 1, 0), "mined this turn");
    assert!(
        !subtraj_coverage_note(9, 0, 2),
        "family already has sub-lessons"
    );
}

#[test]
fn subtraj_check_signal_rules() {
    let code = |v: i64| serde_json::json!({ "exit_code": v });
    assert_eq!(subtraj_check_signal(false, &code(0)), Some(true));
    assert_eq!(subtraj_check_signal(false, &code(1)), Some(false));
    assert_eq!(
        subtraj_check_signal(
            false,
            &serde_json::json!({ "exit_code": 0, "timed_out": true })
        ),
        Some(false),
        "timeout never passes"
    );
    assert_eq!(
        subtraj_check_signal(true, &code(0)),
        Some(false),
        "enclosing error is a fail, never a pass"
    );
    assert_eq!(
        subtraj_check_signal(false, &serde_json::json!({ "passed": true })),
        Some(true)
    );
    assert_eq!(
        subtraj_check_signal(false, &serde_json::json!({ "text": "fine" })),
        None,
        "unknown shape: no signal (never a pass)"
    );
    assert_eq!(
        subtraj_check_signal(false, &serde_json::json!("plain text")),
        None
    );
}
