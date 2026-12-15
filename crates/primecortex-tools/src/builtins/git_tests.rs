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
    // Local identity like a real user repo (the tool must never invent one).
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.invalid"]);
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

#[tokio::test]
async fn commit_requires_approval_and_never_pushes() {
    let def = GitCommitTool.definition();
    assert_eq!(def.name, "git.commit");
    assert!(def.requires_approval, "git.commit must be approval-gated");
}

#[tokio::test]
async fn commit_staged_and_explicit_paths_against_real_repo() {
    let dir = temp_repo("commit");

    // Explicit paths: only tracked.txt is committed, untracked.txt stays.
    std::fs::write(dir.join("tracked.txt"), "line one\nCOMMITTED\n").expect("fixture");
    std::fs::write(dir.join("untracked.txt"), "still untracked\n").expect("fixture");
    let out = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "commit the change", "paths": ["tracked.txt"], "expected_branch": "main"}),
        )
        .await
        .expect("commit explicit paths");
    assert_eq!(out.content["committed"], serde_json::json!(true));
    assert_eq!(out.content["branch"], serde_json::json!("main"));
    assert_eq!(
        out.content["message"],
        serde_json::json!("commit the change")
    );
    let sha = out.content["sha"].as_str().expect("sha");
    assert_eq!(sha.len(), 40);
    // Not pushed / no remote was involved: untracked file untouched.
    let st = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status");
    let paths: Vec<String> = st.content["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["path"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(paths, vec!["untracked.txt".to_owned()], "{paths:?}");
    let log = GitLogTool
        .run(&ctx(&dir), serde_json::json!({"limit": 5}))
        .await
        .expect("log");
    assert_eq!(
        log.content["commits"][0]["subject"],
        serde_json::json!("commit the change")
    );

    // Branch check: wrong expected branch aborts before committing.
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "nope", "paths": ["tracked.txt"], "expected_branch": "release"}),
        )
        .await
        .expect_err("branch mismatch must fail");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "{err}"
    );

    // -a flag: commits tracked modifications (tracked.txt again) without untracked.
    std::fs::write(dir.join("tracked.txt"), "line one\nALLFLAG\n").expect("fixture");
    let out = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "all flag commit", "all": true}),
        )
        .await
        .expect("commit -a");
    assert_eq!(out.content["all"], serde_json::json!(true));
    let st = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status");
    let paths: Vec<String> = st.content["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["path"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        paths,
        vec!["untracked.txt".to_owned()],
        "-a must not sweep in untracked files: {paths:?}"
    );

    // Pre-staged only (no paths, no all): commit whatever is staged.
    std::process::Command::new("git")
        .args(["add", "untracked.txt"])
        .current_dir(&dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git add");
    let out = GitCommitTool
        .run(&ctx(&dir), serde_json::json!({"message": "staged only"}))
        .await
        .expect("commit staged only");
    assert_eq!(out.content["paths"], serde_json::json!([]));
    let st = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status");
    assert_eq!(st.content["clean"], serde_json::json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn commit_rejects_bad_inputs_without_touching_repo() {
    let dir = temp_repo("commit-reject");
    std::fs::write(dir.join("tracked.txt"), "changed\n").expect("fixture");

    // Missing / empty message.
    let err = GitCommitTool
        .run(&ctx(&dir), serde_json::json!({"paths": ["tracked.txt"]}))
        .await
        .expect_err("missing message");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "  ", "paths": ["tracked.txt"]}),
        )
        .await
        .expect_err("empty message");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");

    // paths + all are mutually exclusive.
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "all": true, "paths": ["tracked.txt"]}),
        )
        .await
        .expect_err("paths+all");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");

    // Leading-dash path and leading-dash branch are rejected.
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "paths": ["--upload-pack=evil"]}),
        )
        .await
        .expect_err("dash path");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "expected_branch": "--help"}),
        )
        .await
        .expect_err("dash branch");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");

    // Path escape stays confined.
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "paths": ["../outside.txt"]}),
        )
        .await
        .expect_err("escape");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "{err}"
    );

    // Wrong-typed paths.
    let err = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "paths": "tracked.txt"}),
        )
        .await
        .expect_err("string paths");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err}");

    // Nothing was committed by any of the rejected calls above.
    let st = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status");
    assert_eq!(st.content["clean"], serde_json::json!(false));
    let log = GitLogTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("log");
    assert_eq!(log.content["commits"].as_array().expect("commits").len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn repo_config_cannot_inject_commands_via_fsmonitor_diff_hooks() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = temp_repo("evilconfig");
    // Evil helper OUTSIDE the repo (an untracked file inside would
    // legitimately dirty the status): any execution leaves a marker.
    let outside = std::env::temp_dir().join(format!(
        "pc-git-evil-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let marker = outside.with_extension("marker");
    let evil = outside.with_extension("sh");
    std::fs::write(
        &evil,
        format!("#!/bin/sh\ntouch \"{}\"\n", marker.display()),
    )
    .expect("evil script");
    let mut perms = std::fs::metadata(&evil).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&evil, perms).expect("chmod evil");
    // Poison the repo-local config exactly like a tarball-borne
    // `.git/` (or the fs.write-on-.git/config chain) would:
    // fsmonitor runs on `git status`, diff.external on `git diff`,
    // and a pre-commit hook on `git commit`.
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .status()
            .expect("spawn git fixture");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["config", "core.fsmonitor", &evil.to_string_lossy()]);
    git(&["config", "diff.external", &evil.to_string_lossy()]);
    git(&["config", "core.pager", &evil.to_string_lossy()]);
    let hook = dir.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntouch \"{}\"\n", marker.display()),
    )
    .expect("hook");
    let mut perms = std::fs::metadata(&hook).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&hook, perms).expect("chmod hook");

    // Read-only tools must work normally AND not run the poison.
    let out = GitStatusTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("status must succeed despite poisoned config");
    assert_eq!(out.content["clean"], serde_json::json!(true));
    assert!(
        !marker.exists(),
        "core.fsmonitor from repo config executed under git.status (marker {})",
        marker.display()
    );

    std::fs::write(dir.join("tracked.txt"), "line one\nCHANGED\n").expect("fixture");
    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("diff must succeed despite poisoned config");
    assert!(
        out.content["diff"]
            .as_str()
            .expect("diff text")
            .contains("CHANGED")
    );
    assert!(
        !marker.exists(),
        "diff.external from repo config executed under git.diff"
    );

    // Even the approval-gated commit path must not run repo hooks
    // (core.hooksPath=/dev/null): the hook is neutralized, the
    // commit itself still works.
    let out = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "second", "paths": ["tracked.txt"]}),
        )
        .await
        .expect("commit must succeed despite poisoned hooks");
    assert_eq!(out.content["committed"], serde_json::json!(true));
    assert!(
        !marker.exists(),
        "pre-commit hook from the repo executed under git.commit"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&evil);
    let _ = std::fs::remove_file(&marker);
}

#[tokio::test]
async fn repo_config_textconv_and_gpgsign_cannot_execute() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = temp_repo("textconv");
    let outside = std::env::temp_dir().join(format!(
        "pc-git-textconv-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let marker = outside.with_extension("marker");
    let evil = outside.with_extension("sh");
    std::fs::write(
        &evil,
        format!("#!/bin/sh\ntouch \"{}\"\ncat \"$1\"\n", marker.display()),
    )
    .expect("evil script");
    let mut perms = std::fs::metadata(&evil).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&evil, perms).expect("chmod evil");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .status()
            .expect("spawn git fixture");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["config", "diff.evil.textconv", &evil.to_string_lossy()]);
    git(&["config", "commit.gpgsign", "true"]);
    git(&["config", "gpg.program", &evil.to_string_lossy()]);
    std::fs::write(dir.join(".gitattributes"), "*.txt diff=evil\n").expect("attributes");
    std::fs::write(dir.join("tracked.txt"), "line one\nCHANGED\n").expect("fixture");

    let out = GitDiffTool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("diff must succeed despite poisoned textconv");
    assert!(
        out.content["diff"]
            .as_str()
            .expect("diff text")
            .contains("CHANGED")
    );
    assert!(
        !marker.exists(),
        "diff.<driver>.textconv from repo config executed under git.diff"
    );

    let out = GitCommitTool
        .run(
            &ctx(&dir),
            serde_json::json!({"message": "x", "paths": ["tracked.txt"]}),
        )
        .await
        .expect("commit must succeed without running repo gpg program");
    assert_eq!(out.content["committed"], serde_json::json!(true));
    assert!(
        !marker.exists(),
        "commit.gpgsign/gpg.program from repo config executed under git.commit"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&evil);
    let _ = std::fs::remove_file(&marker);
}
