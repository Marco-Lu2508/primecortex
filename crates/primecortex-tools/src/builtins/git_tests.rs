use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_repo(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-git-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let dir = dir.canonicalize().expect("canonical temp dir");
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
    std::fs::write(dir.join("tracked.txt"), "line one\nline two\n").expect("fixture");
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial fixture commit"]);
    dir
}

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: "test-session".into(),
    }
}

#[tokio::test]
async fn status_diff_and_log_against_real_repo() {
    let dir = temp_repo("happy");
    // Clean right after commit.
    let out = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status must succeed");
    assert_eq!(out.content["clean"], serde_json::json!(true));

    // Modify tracked file + add untracked file.
    std::fs::write(dir.join("tracked.txt"), "line one\nCHANGED\n").expect("fixture");
    std::fs::write(dir.join("untracked.txt"), "new\n").expect("fixture");

    let out = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status must succeed");
    let entries = out.content["entries"].as_array().expect("entries");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().expect("path"))
        .collect();
    assert!(paths.contains(&"tracked.txt"), "got {entries:?}");
    assert!(paths.contains(&"untracked.txt"), "got {entries:?}");

    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("diff must succeed");
    let diff = out.content["diff"].as_str().expect("diff text");
    assert!(diff.contains("CHANGED"), "got {diff}");
    assert!(diff.contains("-line two"), "got {diff}");

    // Path-limited diff sees the same change.
    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({"path": "tracked.txt"}))
        .await
        .expect("path diff must succeed");
    assert!(
        out.content["diff"]
            .as_str()
            .expect("diff")
            .contains("CHANGED")
    );

    // Staged diff is empty until staged, then shows the change.
    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({"cached": true}))
        .await
        .expect("cached diff must succeed");
    assert_eq!(out.content["diff"], serde_json::json!(""));
    std::process::Command::new("git")
        .args(["add", "tracked.txt"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git add");
    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({"cached": true}))
        .await
        .expect("cached diff must succeed");
    assert!(
        out.content["diff"]
            .as_str()
            .expect("diff")
            .contains("CHANGED")
    );

    let out = GitLogTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("log must succeed");
    let commits = out.content["commits"].as_array().expect("commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(
        commits[0]["subject"],
        serde_json::json!("initial fixture commit")
    );
    assert_eq!(commits[0]["author"], serde_json::json!("Test"));
    assert!(commits[0]["sha"].as_str().expect("sha").len() == 40);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rejects_option_like_arguments() {
    let dir = temp_repo("inject");
    for bad in ["--upload-pack=touch pwned", "-n", "--exec=evil"] {
        let err = GitLogTool
            .run(&ctx(&dir), serde_json::json!({"ref": bad}))
            .await
            .expect_err("option-like ref must fail");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "ref {bad:?} -> {err}"
        );
        let err = GitDiffTool
            .run(&ctx(&dir), serde_json::json!({"ref": bad}))
            .await
            .expect_err("option-like ref must fail");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
    }
    // Path escape stays confined.
    let err = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({"path": "../outside.txt"}))
        .await
        .expect_err("path escape must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fails_cleanly_outside_a_repo() {
    let dir = std::env::temp_dir().join(format!(
        "pc-git-norepo-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let dir = dir.canonicalize().expect("canonical temp dir");
    let err = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect_err("non-repo must fail");
    assert!(matches!(err, PrimeCortexError::Tool(_)), "got {err}");
    let _ = std::fs::remove_dir_all(&dir);
}
