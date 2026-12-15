//! Tests for `fs.delete` / `fs.move` (see `fs_manage.rs`).

use super::*;
use crate::{Tool, ToolContext};
use primecortex_types::PrimeCortexError;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_cwd(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-fs-manage-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: "test-session".into(),
    }
}

#[tokio::test]
async fn delete_file_and_recursive_dir() {
    let dir = temp_cwd("del");
    std::fs::write(dir.join("a.txt"), "x").expect("seed");
    std::fs::create_dir_all(dir.join("sub/inner")).expect("mkdir");
    std::fs::write(dir.join("sub/inner/b.txt"), "y").expect("seed b");
    let del = FsDeleteTool;
    // Directory without recursive is refused and stays put.
    let err = del
        .run(&ctx(&dir), serde_json::json!({"path": "sub"}))
        .await
        .expect_err("dir needs recursive");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err:?}");
    assert!(dir.join("sub/inner/b.txt").exists());
    let out = del
        .run(&ctx(&dir), serde_json::json!({"path": "a.txt"}))
        .await
        .expect("delete file");
    assert_eq!(out.content["deleted"], serde_json::json!(true));
    assert!(!dir.join("a.txt").exists());
    del.run(
        &ctx(&dir),
        serde_json::json!({"path": "sub", "recursive": true}),
    )
    .await
    .expect("delete tree");
    assert!(!dir.join("sub").exists());
    // Missing path is an error, never a fake success.
    assert!(
        del.run(&ctx(&dir), serde_json::json!({"path": "gone.txt"}))
            .await
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delete_refuses_escapes_root_and_git() {
    let dir = temp_cwd("esc");
    std::fs::create_dir_all(dir.join(".git")).expect("git dir");
    std::fs::write(dir.join(".git/config"), "x").expect("git config");
    let del = FsDeleteTool;
    for bad in [
        "../evil.txt",
        "/etc/hostname",
        ".",
        ".git",
        ".git/config",
        "a/.git/config",
    ] {
        let err = del
            .run(&ctx(&dir), serde_json::json!({"path": bad}))
            .await
            .expect_err("escape must fail");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{bad}: {err:?}"
        );
    }
    assert!(dir.join(".git/config").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delete_refuses_case_variant_git_dirs() {
    // On case-insensitive filesystems `.GIT`/`Git` name the same
    // directory as `.git`; the refusal must not depend on case.
    let dir = temp_cwd("gitcase");
    std::fs::create_dir_all(dir.join(".GIT")).expect("upper git dir");
    std::fs::write(dir.join(".GIT/config"), "x").expect("upper config");
    std::fs::create_dir_all(dir.join(".Git")).expect("mixed git dir");
    std::fs::write(dir.join(".Git/HEAD"), "x").expect("mixed head");
    let del = FsDeleteTool;
    for bad in [".GIT", ".GIT/config", ".Git/HEAD"] {
        let err = del
            .run(&ctx(&dir), serde_json::json!({"path": bad}))
            .await
            .expect_err("case-variant .git must be refused");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{bad}: {err:?}"
        );
    }
    std::fs::write(dir.join("a.txt"), "a").expect("seed");
    let mv = FsMoveTool;
    let err = mv
        .run(
            &ctx(&dir),
            serde_json::json!({"from": "a.txt", "to": ".GIT/moved.txt"}),
        )
        .await
        .expect_err("move into .GIT must be refused");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    assert!(dir.join(".GIT/config").exists() || dir.join(".Git/HEAD").exists());
    assert!(dir.join("a.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn delete_and_move_refuse_symlink_escape() {
    let dir = temp_cwd("sym");
    let outside = temp_cwd("sym-out");
    std::fs::write(outside.join("secret.txt"), "s").expect("secret");
    std::os::unix::fs::symlink(&outside, dir.join("link")).expect("symlink");
    let del = FsDeleteTool;
    let err = del
        .run(&ctx(&dir), serde_json::json!({"path": "link/secret.txt"}))
        .await
        .expect_err("symlink escape must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    std::fs::write(dir.join("a.txt"), "a").expect("seed");
    let mv = FsMoveTool;
    assert!(
        mv.run(
            &ctx(&dir),
            serde_json::json!({"from": "a.txt", "to": "link/moved.txt"})
        )
        .await
        .is_err()
    );
    assert!(dir.join("a.txt").exists());
    assert!(outside.join("secret.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn move_renames_and_enforces_overwrite_rules() {
    let dir = temp_cwd("move");
    std::fs::write(dir.join("a.txt"), "A").expect("seed a");
    std::fs::write(dir.join("b.txt"), "B").expect("seed b");
    let mv = FsMoveTool;
    // Overwrite refused by default; both files stay put.
    let err = mv
        .run(
            &ctx(&dir),
            serde_json::json!({"from": "a.txt", "to": "b.txt"}),
        )
        .await
        .expect_err("overwrite must be refused");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)), "{err:?}");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).expect("a"), "A");
    assert_eq!(std::fs::read_to_string(dir.join("b.txt")).expect("b"), "B");
    // Explicit overwrite replaces the destination.
    let out = mv
        .run(
            &ctx(&dir),
            serde_json::json!({"from": "a.txt", "to": "b.txt", "overwrite": true}),
        )
        .await
        .expect("overwrite move");
    assert_eq!(out.content["overwritten"], serde_json::json!(true));
    assert_eq!(std::fs::read_to_string(dir.join("b.txt")).expect("b"), "A");
    assert!(!dir.join("a.txt").exists());
    // Move into a not-yet-existing parent directory.
    mv.run(
        &ctx(&dir),
        serde_json::json!({"from": "b.txt", "to": "new/deep/c.txt"}),
    )
    .await
    .expect("move with new parents");
    assert_eq!(
        std::fs::read_to_string(dir.join("new/deep/c.txt")).expect("c"),
        "A"
    );
    // Missing source and .git destinations are refused.
    assert!(
        mv.run(
            &ctx(&dir),
            serde_json::json!({"from": "nope.txt", "to": "x.txt"})
        )
        .await
        .is_err()
    );
    let err = mv
        .run(
            &ctx(&dir),
            serde_json::json!({"from": "new/deep/c.txt", "to": ".git/c.txt"}),
        )
        .await
        .expect_err("git destination must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn definitions_are_mutating_without_approval() {
    for (tool, name) in [
        (FsDeleteTool.definition(), "fs.delete"),
        (FsMoveTool.definition(), "fs.move"),
    ] {
        assert_eq!(tool.name, name);
        assert!(tool.mutates && !tool.requires_approval, "{tool:?}");
        assert!(
            tool.description.matches(". ").count() <= 2,
            "{name} description must be at most two sentences"
        );
    }
}
