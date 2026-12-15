// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Integration test: drive every Phase-1 built-in through the public
//! registry against a temp workspace with fixture files and a real
//! git repository. No network, no model — local fixtures only.

use primecortex_tools::{ToolContext, builtin_registry};
use primecortex_types::{ToolCall, ToolDefinition};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-integration-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn ctx(dir: &Path) -> ToolContext {
    ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "integration".into(),
    }
}

async fn call(
    registry: &primecortex_tools::ToolRegistry,
    context: &ToolContext,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let output = registry
        .dispatch(
            context,
            &ToolCall {
                id: format!("call-{name}"),
                name: name.to_owned(),
                arguments,
            },
        )
        .await
        .expect("tool call must succeed");
    assert!(
        !output.is_error,
        "{name} returned error: {}",
        output.content
    );
    output.content
}

#[tokio::test]
async fn builtin_registry_covers_phase1_surface() {
    let registry = builtin_registry();
    let defs: Vec<ToolDefinition> = registry.definitions();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    for expected in [
        "fs.read",
        "fs.write",
        "fs.edit",
        "fs.ls",
        "fs.grep",
        "shell.run",
        "git.status",
        "git.diff",
        "git.log",
        "image.read",
        "diff.view",
        "code.exec",
        "browser.fetch",
    ] {
        assert!(
            names.contains(&expected),
            "missing {expected}; got {names:?}"
        );
    }
    let shell = defs
        .iter()
        .find(|d| d.name == "shell.run")
        .expect("shell def");
    assert!(shell.requires_approval, "shell.run must require approval");
    let code_exec = defs
        .iter()
        .find(|d| d.name == "code.exec")
        .expect("code.exec def");
    assert!(
        code_exec.requires_approval,
        "code.exec must require approval"
    );
    let image = defs
        .iter()
        .find(|d| d.name == "image.read")
        .expect("image.read def");
    assert!(!image.requires_approval);
    let diff_view = defs
        .iter()
        .find(|d| d.name == "diff.view")
        .expect("diff.view def");
    assert!(!diff_view.requires_approval);
    let read = defs.iter().find(|d| d.name == "fs.read").expect("read def");
    assert!(!read.requires_approval);
}

#[tokio::test]
async fn full_flow_write_edit_read_ls_grep_shell_git() {
    let dir = temp_workspace("flow");
    git(&dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("seed.txt"), "seed needle line\n").expect("fixture");
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "seed fixtures"]);

    let registry = builtin_registry();
    let context = ctx(&dir);

    // fs.write creates nested paths.
    let out = call(
        &registry,
        &context,
        "fs.write",
        serde_json::json!({"path": "notes/todo.txt", "content": "remember needle here\n"}),
    )
    .await;
    assert_eq!(out["created"], serde_json::json!(true));
    assert_eq!(out["path"], serde_json::json!("notes/todo.txt"));

    // fs.read reads it back.
    let out = call(
        &registry,
        &context,
        "fs.read",
        serde_json::json!({"path": "notes/todo.txt"}),
    )
    .await;
    assert_eq!(out["content"], serde_json::json!("remember needle here\n"));

    // fs.edit replaces the unique occurrence.
    let out = call(
        &registry,
        &context,
        "fs.edit",
        serde_json::json!({
            "path": "notes/todo.txt",
            "old_string": "needle",
            "new_string": "thread"
        }),
    )
    .await;
    assert_eq!(out["replacements"], serde_json::json!(1));
    let out = call(
        &registry,
        &context,
        "fs.read",
        serde_json::json!({"path": "notes/todo.txt"}),
    )
    .await;
    assert_eq!(out["content"], serde_json::json!("remember thread here\n"));

    // fs.ls sees the tree.
    let out = call(&registry, &context, "fs.ls", serde_json::json!({})).await;
    let entries = out["entries"].as_array().expect("entries");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().expect("path"))
        .collect();
    assert!(paths.contains(&"notes/todo.txt"), "got {paths:?}");
    assert!(paths.contains(&"seed.txt"), "got {paths:?}");

    // fs.grep finds the seed but not the edited token anymore.
    let out = call(
        &registry,
        &context,
        "fs.grep",
        serde_json::json!({"pattern": "needle"}),
    )
    .await;
    let matches = out["matches"].as_array().expect("matches");
    assert_eq!(matches.len(), 1, "got {matches:?}");
    assert_eq!(matches[0]["path"], serde_json::json!("seed.txt"));

    // shell.run writes through the shell and reports exit code 0.
    let out = call(
        &registry,
        &context,
        "shell.run",
        serde_json::json!({"command": "printf shell-was-here > shell.txt && cat shell.txt"}),
    )
    .await;
    assert_eq!(out["exit_code"], serde_json::json!(0));
    assert_eq!(out["stdout"], serde_json::json!("shell-was-here"));
    assert_eq!(
        std::fs::read_to_string(dir.join("shell.txt")).expect("shell file"),
        "shell-was-here"
    );

    // git.* sees the untracked additions and the log.
    let out = call(&registry, &context, "git.status", serde_json::json!({})).await;
    let entries = out["entries"].as_array().expect("entries");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().expect("path"))
        .collect();
    assert!(
        paths.contains(&"notes/todo.txt") || paths.contains(&"notes/"),
        "got {paths:?}"
    );
    assert!(paths.contains(&"shell.txt"), "got {paths:?}");
    assert_eq!(out["clean"], serde_json::json!(false));

    let out = call(&registry, &context, "git.log", serde_json::json!({})).await;
    let commits = out["commits"].as_array().expect("commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["subject"], serde_json::json!("seed fixtures"));

    let out = call(
        &registry,
        &context,
        "git.diff",
        serde_json::json!({"path": "notes/todo.txt"}),
    )
    .await;
    // Untracked files do not appear in git diff; empty is correct here,
    // but the call itself must succeed and be confined.
    assert!(out["diff"].as_str().expect("diff").is_empty());

    // fs.write escape attempts stay confined through the registry too.
    let err = registry
        .dispatch(
            &context,
            &ToolCall {
                id: "escape".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "../escape.txt", "content": "x"}),
            },
        )
        .await
        .expect_err("escape must fail");
    assert!(format!("{err}").contains("escapes workspace"));

    let _ = std::fs::remove_dir_all(&dir);
}
