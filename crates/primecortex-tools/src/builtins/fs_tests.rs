use super::*;
use crate::{Tool, ToolContext};
use primecortex_types::PrimeCortexError;

use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_cwd(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-fs-search-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

fn ctx(cwd: &std::path::Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: "test-session".into(),
    }
}

#[tokio::test]
async fn ls_lists_recursively_and_shows_hidden() {
    let dir = temp_cwd("ls");
    std::fs::create_dir_all(dir.join("sub")).expect("fixture");
    std::fs::write(dir.join("a.txt"), "a").expect("fixture");
    std::fs::write(dir.join(".hidden"), "h").expect("fixture");
    std::fs::write(dir.join("sub/b.txt"), "b").expect("fixture");
    let tool = ListDirTool;
    let out = tool
        .run(&ctx(&dir), serde_json::json!({}))
        .await
        .expect("ls must succeed");
    let entries = out.content["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| e["path"].as_str().expect("path").to_owned())
        .collect::<Vec<_>>();
    assert!(entries.contains(&"a.txt".to_owned()), "got {entries:?}");
    assert!(entries.contains(&".hidden".to_owned()), "got {entries:?}");
    assert!(entries.contains(&"sub/".to_owned()), "got {entries:?}");
    assert!(entries.contains(&"sub/b.txt".to_owned()), "got {entries:?}");
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "sub", "recursive": false}),
        )
        .await
        .expect("ls sub must succeed");
    let entries = out.content["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| e["path"].as_str().expect("path").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(entries, vec!["sub/b.txt".to_owned()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ls_truncates_and_rejects_escape() {
    let dir = temp_cwd("ls-limit");
    for i in 0..5 {
        std::fs::write(dir.join(format!("f{i}.txt")), "x").expect("fixture");
    }
    let tool = ListDirTool;
    let out = tool
        .run(&ctx(&dir), serde_json::json!({"limit": 2}))
        .await
        .expect("ls must succeed");
    assert_eq!(out.content["entries"].as_array().expect("array").len(), 2);
    assert_eq!(out.content["truncated"], serde_json::json!(true));
    let err = tool
        .run(&ctx(&dir), serde_json::json!({"path": "../outside"}))
        .await
        .expect_err("escape must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_finds_regex_and_literal_skipping_binary_and_ignored() {
    let dir = temp_cwd("grep");
    std::fs::write(dir.join(".gitignore"), "*.log\n").expect("fixture");
    std::fs::write(
        dir.join("main.rs"),
        "fn needle_helper() {}\nlet needle = 1;\nno match here\n",
    )
    .expect("fixture");
    std::fs::create_dir_all(dir.join("src")).expect("fixture");
    std::fs::write(dir.join("src/lib.rs"), "NEEDLE upper\nplain needle\n").expect("fixture");
    std::fs::write(dir.join("ignored.log"), "needle in log\n").expect("fixture");
    std::fs::write(dir.join("blob.bin"), b"needle\x00binary").expect("fixture");

    let tool = GrepTool;
    let out = tool
        .run(&ctx(&dir), serde_json::json!({"pattern": "needle"}))
        .await
        .expect("grep must succeed");
    let matches = out.content["matches"].as_array().expect("matches");
    let paths: Vec<&str> = matches
        .iter()
        .map(|m| m["path"].as_str().expect("path"))
        .collect();
    assert!(paths.contains(&"main.rs"), "got {matches:?}");
    assert!(paths.contains(&"src/lib.rs"), "got {matches:?}");
    assert!(
        !paths.iter().any(|p| p.ends_with(".log")),
        "got {matches:?}"
    );
    assert!(!paths.contains(&"blob.bin"), "got {matches:?}");

    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"pattern": "NEEDLE", "literal": true}),
        )
        .await
        .expect("literal grep must succeed");
    assert_eq!(out.content["matches"].as_array().expect("matches").len(), 1);

    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"pattern": "NEEDLE", "case_insensitive": true}),
        )
        .await
        .expect("case-insensitive grep must succeed");
    assert!(
        out.content["matches"].as_array().expect("matches").len() >= 3,
        "got {}",
        out.content["matches"]
    );

    let err = tool
        .run(&ctx(&dir), serde_json::json!({"pattern": "([invalid"}))
        .await
        .expect_err("invalid regex must fail");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)));

    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"pattern": "needle", "limit": 1}),
        )
        .await
        .expect("limited grep must succeed");
    assert_eq!(out.content["matches"].as_array().expect("matches").len(), 1);
    assert_eq!(out.content["truncated"], serde_json::json!(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_truncates_long_lines() {
    let dir = temp_cwd("grep-long");
    let long_line = format!("{}needle{}", "x".repeat(500), "y".repeat(500));
    std::fs::write(dir.join("long.txt"), format!("{long_line}\n")).expect("fixture");
    let tool = GrepTool;
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"pattern": "needle", "max_line_length": 50}),
        )
        .await
        .expect("grep must succeed");
    let text = out.content["matches"][0]["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(
        text.chars().count() <= 51,
        "got {} chars",
        text.chars().count()
    );
    assert!(text.ends_with('…'));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_supports_line_offset_limit_and_caps_large_files() {
    let dir = temp_cwd("read-range");
    let mut big = String::new();
    for i in 1..=500 {
        big.push_str(&format!("line-{i}\n"));
    }
    std::fs::write(dir.join("big.txt"), &big).expect("fixture");
    let tool = ReadFileTool;

    // Default read on a 500-line file caps at 400 lines with next_offset=401.
    let out = tool
        .run(&ctx(&dir), serde_json::json!({"path": "big.txt"}))
        .await
        .expect("default capped read");
    assert_eq!(out.content["total_lines"], serde_json::json!(500));
    assert_eq!(out.content["end_line"], serde_json::json!(400));
    assert_eq!(out.content["truncated"], serde_json::json!(true));
    assert_eq!(out.content["next_offset"], serde_json::json!(401));

    // Explicit range read returns exact slice.
    let slice = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "big.txt", "offset": 401, "limit": 10}),
        )
        .await
        .expect("ranged read");
    assert_eq!(slice.content["start_line"], serde_json::json!(401));
    assert_eq!(slice.content["end_line"], serde_json::json!(410));
    assert_eq!(slice.content["truncated"], serde_json::json!(true));
    assert_eq!(slice.content["next_offset"], serde_json::json!(411));
    assert!(
        slice.content["content"]
            .as_str()
            .unwrap()
            .starts_with("line-401\n")
    );

    // Offset 0 is rejected cleanly.
    let err = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "big.txt", "offset": 0}),
        )
        .await
        .expect_err("offset 0 rejected");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_refuses_oversized_file_via_metadata_before_reading() {
    let dir = temp_cwd("read-oversized");
    // Sparse file just over the cap: metadata len is huge but no
    // real bytes are written, so only a metadata-first check refuses
    // it cheaply (the old whole-file read would load it all).
    let file = std::fs::File::create(dir.join("huge.txt")).expect("create");
    file.set_len(MAX_READ_FILE_BYTES + 1).expect("sparse");
    drop(file);
    let tool = ReadFileTool;
    let err = tool
        .run(&ctx(&dir), serde_json::json!({"path": "huge.txt"}))
        .await
        .expect_err("oversized file must be refused");
    assert!(err.to_string().contains("cap"), "got: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_caps_single_huge_line_without_loading_it() {
    let dir = temp_cwd("read-huge-line");
    std::fs::write(dir.join("long.txt"), "x".repeat(200_000)).expect("fixture");
    let tool = ReadFileTool;
    let out = tool
        .run(&ctx(&dir), serde_json::json!({"path": "long.txt"}))
        .await
        .expect("huge line read must succeed capped");
    let content = out.content["content"].as_str().expect("content");
    assert!(
        content.len() <= MAX_READ_BYTES,
        "got {} bytes",
        content.len()
    );
    assert_eq!(out.content["truncated"], serde_json::json!(true));
    assert_eq!(out.content["total_lines"], serde_json::json!(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn grep_does_not_follow_symlink_out_of_workspace() {
    let dir = temp_cwd("grep-symlink");
    let outside = temp_cwd("grep-symlink-out");
    std::fs::write(outside.join("secret.txt"), "needle outside\n").expect("fixture");
    std::fs::write(dir.join("real.txt"), "needle inside\n").expect("fixture");
    std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).expect("symlink");
    let tool = GrepTool;
    let out = tool
        .run(&ctx(&dir), serde_json::json!({"pattern": "needle"}))
        .await
        .expect("grep must succeed");
    let matches = out.content["matches"].as_array().expect("matches");
    let paths: Vec<&str> = matches
        .iter()
        .map(|m| m["path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, vec!["real.txt"], "got {paths:?}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}
