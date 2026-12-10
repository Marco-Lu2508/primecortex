use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_repo(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-diffview-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let dir = dir.canonicalize().expect("canonical");
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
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
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").expect("fixture a");
    std::fs::write(dir.join("b.txt"), "one\n").expect("fixture b");
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "seed"]);
    dir
}

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: "diff-view-test".into(),
    }
}

#[tokio::test]
async fn diff_view_single_file_reports_metadata() {
    let dir = temp_repo("single");
    std::fs::write(dir.join("a.txt"), "alpha\nCHANGED\n").expect("modify a");
    std::fs::write(dir.join("b.txt"), "two\n").expect("modify b");

    let out = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({"path": "a.txt"}))
        .await
        .expect("diff.view must succeed");
    assert_eq!(out.content["path"], serde_json::json!("a.txt"));
    let diff = out.content["diff"].as_str().expect("diff text");
    assert!(diff.contains("-beta"), "deletion expected: {diff}");
    assert!(diff.contains("+CHANGED"), "addition expected: {diff}");
    assert_eq!(out.content["additions"], serde_json::json!(1));
    assert_eq!(out.content["deletions"], serde_json::json!(1));
    assert!(!DiffViewTool.definition().requires_approval);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn diff_view_whole_tree_and_staged() {
    let dir = temp_repo("whole");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").expect("modify a");

    let out = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("whole-tree diff");
    assert_eq!(out.content["path"], serde_json::json!("."));
    assert!(out.content["diff"].as_str().expect("diff").contains("+gamma"));

    // Stage, then staged view shows it and working-tree view is clean.
    let status = std::process::Command::new("git")
        .args(["add", "a.txt"])
        .current_dir(&dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git add");
    assert!(status.success());
    let out = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({"path": "a.txt", "staged": true}))
        .await
        .expect("staged diff");
    assert_eq!(out.content["staged"], serde_json::json!(true));
    assert!(out.content["diff"].as_str().expect("diff").contains("+gamma"));

    let out = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({"path": "a.txt"}))
        .await
        .expect("working diff after stage");
    assert!(out.content["diff"].as_str().expect("diff").is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn diff_view_rejects_escape_and_dash_ref() {
    let dir = temp_repo("guard");
    let err = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({"path": "../outside.txt"}))
        .await
        .expect_err("escape must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)), "got: {err:?}");

    let err = DiffViewTool
        .run(&ctx(&dir), serde_json::json!({"path": "a.txt", "ref": "--help"}))
        .await
        .expect_err("dash ref must fail");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "got: {err:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
