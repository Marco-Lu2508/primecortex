//! Agent tests: fail-closed async checkpoints (T7B item 3).
//!
//! A mutating `fs.write` whose pre-dispatch snapshot cannot be
//! written must NOT run (checkpoints on), and must run when the
//! operator disabled checkpoints. The snapshot failure is forced
//! deterministically: `.primecortex` is a regular FILE, so the
//! checkpoint store cannot create its directory tree.

use primecortex_tools::builtins::WriteFileTool;
use primecortex_tools::{ToolContext, ToolRegistry};

use super::super::*;
use super::common::*;

fn write_registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(WriteFileTool));
    Arc::new(r)
}

fn write_agent(checkpoints: bool) -> Agent {
    let provider = round_scripted(vec![
        Some(call_req(
            "w1",
            "fs.write",
            serde_json::json!({"path": "note.txt", "content": "must not land"}),
        )),
        None,
    ]);
    let cfg = AgentConfig {
        checkpoints,
        ..AgentConfig::default()
    };
    Agent::new(Arc::new(provider), write_registry(), cfg)
}

#[tokio::test]
async fn failed_checkpoint_blocks_the_mutating_call_fail_closed() {
    let ws = temp_dir("checkpoint-blocked");
    std::fs::write(ws.join(".primecortex"), "a file, not a directory").expect("blocker file");
    let agent = write_agent(true);
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-ckpt-block".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert!(
        !ws.join("note.txt").exists(),
        "mutating call must NOT run when its checkpoint snapshot failed"
    );
    assert!(
        out.tools_run.is_empty(),
        "blocked call never executed: {:?}",
        out.tools_run
    );
    let results = tool_results(&history);
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].0, "blocked result is an error: {}", results[0].1);
    assert!(
        results[0].1.contains("checkpoint snapshot"),
        "honest blocked reason: {}",
        results[0].1
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn disabled_checkpoints_let_the_mutating_call_run() {
    let ws = temp_dir("checkpoint-disabled");
    std::fs::write(ws.join(".primecortex"), "a file, not a directory").expect("blocker file");
    let agent = write_agent(false);
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-ckpt-off".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["fs.write".to_owned()]);
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).expect("written"),
        "must not land"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn successful_checkpoint_snapshots_before_the_mutation() {
    let ws = temp_dir("checkpoint-ok");
    std::fs::write(ws.join("note.txt"), "original").expect("seed");
    let agent = write_agent(true);
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-ckpt-ok".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["fs.write".to_owned()]);
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).expect("written"),
        "must not land"
    );
    let store = crate::checkpoint::CheckpointStore::new(&ws);
    let latest = store
        .latest("s-ckpt-ok")
        .expect("list")
        .expect("snapshot recorded");
    assert_eq!(latest.entries.len(), 1);
    assert_eq!(latest.entries[0].rel_path, "note.txt");
    let _ = std::fs::remove_dir_all(&ws);
}
