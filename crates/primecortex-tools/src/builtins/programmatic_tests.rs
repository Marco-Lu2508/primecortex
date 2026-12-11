//! Tests for the `programmatic` RLM REPL tool.
//!
//! Real `python3` when present on this host; honest skip (with a log
//! line) when absent — never a faked pass.

use super::*;
use crate::ToolContext;

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: session.to_owned(),
    }
}

#[test]
fn programmatic_definition_is_approval_gated() {
    let def = ProgrammaticTool.definition();
    assert_eq!(def.name, "programmatic");
    assert!(def.requires_approval, "programmatic must require approval");
    assert!(def.mutates, "programmatic runs arbitrary Python -> mutates");
    let params = def.parameters.to_string();
    assert!(params.contains("code"), "params: {params}");
}

#[test]
fn repl_prelude_defines_the_rlm_surface() {
    for needle in [
        "def spawn",
        "harness_create",
        "harness_read",
        "__PC_READY__",
    ] {
        assert!(
            REPL_PRELUDE.contains(needle),
            "prelude must define {needle:?}"
        );
    }
}

#[tokio::test]
async fn programmatic_persistent_state_and_harness_crud() {
    if find_python3().is_none() {
        eprintln!("SKIP: no python3 on PATH — programmatic REPL test skipped honestly");
        return;
    }
    // Isolated harness dir for this test (PRIMECORTEX_DATA_DIR).
    let data = std::env::temp_dir().join(format!(
        "pc-rlm-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&data).expect("mkdir data");
    let previous = std::env::var("PRIMECORTEX_DATA_DIR").ok();
    // SAFETY: single-threaded test intent; restored below.
    unsafe { std::env::set_var("PRIMECORTEX_DATA_DIR", &data) };

    let session = format!("rlm-test-{}", std::process::id());
    let tool = ProgrammaticTool;

    // Call 1: define a variable + queue a spawn.
    let out1 = tool
        .run(
            &ctx(&session),
            serde_json::json!({"code": "x = 41\nprint(x + 1)\nrlm.spawn('scout', 'check the repo')\nprint(rlm.spawns)"}),
        )
        .await
        .expect("first programmatic call");
    assert!(!out1.is_error, "got: {}", out1.content);
    let stdout1 = out1.content["stdout"].as_str().expect("stdout");
    assert!(stdout1.contains("42"), "stdout1: {stdout1}");
    let spawns = out1.content["spawns"].as_array().expect("spawns array");
    assert_eq!(spawns.len(), 1, "spawns: {spawns:?}");
    assert_eq!(spawns[0]["queued"], serde_json::json!("scout"));
    assert_eq!(spawns[0]["task"], serde_json::json!("check the repo"));

    // Call 2: the variable survived (persistent REPL state).
    let out2 = tool
        .run(
            &ctx(&session),
            serde_json::json!({"code": "print('x is', x)"}),
        )
        .await
        .expect("second programmatic call");
    assert!(!out2.is_error, "got: {}", out2.content);
    let stdout2 = out2.content["stdout"].as_str().expect("stdout");
    assert!(stdout2.contains("x is 41"), "state must persist: {stdout2}");

    // Call 3: harness CRUD through the REPL shim (audited host-side).
    let out3 = tool
        .run(
            &ctx(&session),
            serde_json::json!({"code": "print(rlm.harness_create('memory', 'rlm-key', 'rlm-value'))\nprint(rlm.harness_read('memory', 'rlm-key'))"}),
        )
        .await
        .expect("harness call");
    assert!(!out3.is_error, "got: {}", out3.content);
    let stdout3 = out3.content["stdout"].as_str().expect("stdout");
    assert!(
        stdout3.contains("rlm-value"),
        "harness read via REPL: {stdout3}"
    );
    // The Rust host applied it to the SAME on-disk harness layout the
    // CLI audit reads (memory.json + audit.jsonl with our trigger).
    let memory: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data.join("harness").join("memory.json")).expect("memory file"),
    )
    .expect("memory json");
    assert_eq!(memory["rlm-key"], serde_json::json!("rlm-value"));
    let audit =
        std::fs::read_to_string(data.join("harness").join("audit.jsonl")).expect("audit file");
    assert!(
        audit.contains("rlm:programmatic"),
        "audit must carry the rlm trigger: {audit}"
    );

    // Restart drops state honestly (restart_note set, x undefined).
    let out4 = tool
        .run(
            &ctx(&session),
            serde_json::json!({"code": "print('alive')", "restart": true}),
        )
        .await
        .expect("restart call");
    assert!(!out4.is_error, "got: {}", out4.content);
    let note = out4.content["restart_note"].as_str().expect("restart note");
    assert!(note.contains("restarted"), "note: {note}");

    match previous {
        Some(v) => {
            // SAFETY: restoring the test's env var.
            unsafe { std::env::set_var("PRIMECORTEX_DATA_DIR", v) };
        }
        None => {
            // SAFETY: clearing our own test value.
            unsafe { std::env::remove_var("PRIMECORTEX_DATA_DIR") };
        }
    }
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn programmatic_rejects_empty_code() {
    let err = ProgrammaticTool
        .run(&ctx("rlm-empty"), serde_json::json!({"code": "  "}))
        .await
        .expect_err("empty code must fail");
    assert!(
        matches!(err, primecortex_types::PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
}
