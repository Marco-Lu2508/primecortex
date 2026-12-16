//! Code Mode gate surface tests (W2 integration item 2): every
//! agent builder that enables Code Mode attaches
//! `Agent::with_codemode_gate`, so an inner `codemode.execute`
//! call is decided by the agent's guardrails/approvers — a
//! mutating inner `fs.write` runs only when the surface approver
//! approves, and is refused with the gate's own denial otherwise.
//! Without the gate the tools crate refuses the inner mutating
//! call outright ("wire one with CodeModeExecuteTool::with_gate")
//! and the file is never written either way; the assertions below
//! distinguish the two mechanisms (file written on approve
//! surfaces; gate denial phrase, not the tools-crate refusal, on
//! deny surfaces).
//!
//! Surfaces covered here: web turn runner, central `build_agent`
//! (run/repl/gateways), batch. The schedule ticker is covered in
//! the library crate tests (`fire_one_turn`), TUI in
//! `tui/runtime.rs` tests, ACP in `primecortex-acp` server tests,
//! and wave/subagent children in `primecortex-orchestrate` tests
//! (all share the same `with_codemode_gate` attach-after-approver
//! wiring).

use crate::commands::{BatchTaskItem, build_agent, run_one_batch_task};
use primecortex_cli::web::{AgentTurnRunner, ApprovalHub, ApprovalMode, TurnRunner};
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_provider::fake::ScriptedToolProvider;
use primecortex_tools::{ToolContext, builtin_registry};
use primecortex_types::{Message, Session};
use std::sync::Arc;

/// Inner mutating call the scripted provider asks Code Mode to run.
fn write_script() -> String {
    r#"invoke("fs.write", #{ path: "inner.txt", content: "via-gate" })"#.to_owned()
}

fn scripted_provider() -> Arc<dyn Provider> {
    Arc::new(ScriptedToolProvider::one_call(
        "codemode.execute",
        serde_json::json!({ "code": write_script() }),
    ))
}

/// Approval-gated inner call (`shell.run` requires approval), for
/// deny surfaces: the gate must deny it when no approver is wired.
fn shell_scripted_provider() -> Arc<dyn Provider> {
    Arc::new(ScriptedToolProvider::one_call(
        "codemode.execute",
        serde_json::json!({
            "code": r#"invoke("shell.run", #{ command: "printf via-gate > inner.txt" })"#
        }),
    ))
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-codemode-surface-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

/// Deny-surface config: trifecta off so the outer `codemode.execute`
/// call itself needs no approval and the script reaches the gate
/// (which then sees the inner write's approval floor).
fn deny_cfg() -> AgentConfig {
    let mut cfg = AgentConfig::default();
    cfg.guardrails.trifecta = primecortex_core::guardrails::TrifectaMode::Off;
    // Entitled-allow for the outer codemode call only (its
    // definition requires approval, which these surfaces have no
    // approver for); the inner gated call still hits the floor.
    cfg.guardrails.rules = Some(
        primecortex_core::PolicyRuleSet::from_toml(
            "[[rule]]\ntool = \"codemode.execute\"\naction = \"allow\"\n",
        )
        .expect("rules"),
    );
    cfg
}

#[tokio::test]
async fn web_turn_inner_write_runs_through_the_gate() {
    let dir = temp_dir("web");
    let runner = AgentTurnRunner::new(
        scripted_provider(),
        Arc::new(builtin_registry()),
        AgentConfig::default(),
    );
    let approvals = Arc::new(ApprovalHub::default());
    approvals.set_mode(ApprovalMode::FullAuto);
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let session = Session::new_draft("fake", "fake-model", dir.to_string_lossy().as_ref());
    let mut history: Vec<Message> = Vec::new();
    let out = runner
        .run_turn(
            session.id,
            &mut history,
            "write via codemode".to_owned(),
            tx,
            approvals,
            &dir.to_string_lossy(),
            false,
        )
        .await
        .expect("web turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("inner.txt")).expect("inner write ran via gate"),
        "via-gate"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn central_build_agent_inner_write_runs_through_the_gate() {
    let dir = temp_dir("central");
    let store = Arc::new(primecortex_core::SessionStore::in_memory().expect("store"));
    let session = Session::new_draft("fake", "fake-model", dir.to_string_lossy().as_ref());
    // Pin rich profile + approve-all, isolated data dir (rules/
    // trust loading must not see the host data dir; the rich
    // profile keeps codemode.execute visible regardless of any
    // host PRIMECORTEX_PROFILE).
    let flags = crate::cli::Flags {
        agent: crate::cli::AgentFlags {
            approve_all: true,
            profile: Some("rich".to_owned()),
            ..Default::default()
        },
        common: crate::cli::CommonFlags {
            data_dir: Some(dir.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    let agent = build_agent(
        scripted_provider(),
        Arc::new(builtin_registry()),
        &flags,
        &store,
        &session,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: session.id.to_string(),
    };
    let mut history: Vec<Message> = Vec::new();
    let out = agent
        .run_turn(&mut history, "write via codemode", &ctx)
        .await
        .expect("central turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(
        dir.join("inner.txt").exists(),
        "inner write ran via gate; turn text: {}",
        out.text
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("inner.txt")).expect("inner write ran via gate"),
        "via-gate"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn batch_inner_write_is_decided_by_the_gate() {
    let dir = temp_dir("batch");
    let record = run_one_batch_task(
        shell_scripted_provider(),
        Arc::new(builtin_registry()),
        deny_cfg(),
        None,
        dir.to_string_lossy().into_owned(),
        BatchTaskItem {
            index: 0,
            prompt: "write via codemode".to_owned(),
        },
    )
    .await;
    assert!(
        !dir.join("inner.txt").exists(),
        "no approver on batch: inner write must be refused"
    );
    let text = serde_json::to_string(&record).expect("record json");
    assert!(
        text.contains("denied: no interactive approver in this run (headless)"),
        "gate denial must decide the inner call: {text}"
    );
    assert!(
        !text.contains("CodeModeExecuteTool::with_gate"),
        "tools-crate refusal must not be what decided it: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
