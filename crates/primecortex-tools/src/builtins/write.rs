//! `fs.write` — write a UTF-8 text file, confined and atomic where sensible.
//!
//! Content is written to a temporary file in the target directory and
//! renamed over the target, so a crash mid-write never leaves a torn
//! file. Parent directories are created as needed. An existing file is
//! overwritten; the caller decides based on `created`/`bytes` in the
//! result.

use super::path::{atomic_write, relative_display, required_string, resolve_confined_no_git};
use super::write_preview::{content_preview, count_lines, is_binary_content};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{Result, ToolDefinition, ToolOutput};

/// `fs.write` — create or replace a text file inside the workspace.
pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.write".to_owned(),
            description:
                "Write UTF-8 text content to a file inside the workspace, creating parent \
                 directories as needed. Existing files are replaced atomically. The result \
                 carries `content_preview` (the first ≤240 chars of the real file content \
                 after the write, `null` with `binary: true` for binary content) and \
                 `lines`, so no follow-up read is needed to verify the write."
                    .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file path."},
                    "content": {"type": "string", "description": "Complete file content."}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = required_string(&arguments, "path")?;
        let content = required_string(&arguments, "content")?;
        let full = resolve_confined_no_git(&ctx.cwd, &path_arg)?;
        let existed = full.is_file();
        let bytes = content.len();
        atomic_write(&full, content.as_bytes()).await?;
        let base = std::path::Path::new(&ctx.cwd)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(&ctx.cwd));
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &full),
            "bytes": bytes,
            "created": !existed,
            "content_preview": content_preview(content.as_bytes()),
            "lines": count_lines(content.as_bytes()),
            "binary": is_binary_content(content.as_bytes()),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolContext;
    use primecortex_types::PrimeCortexError;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn temp_cwd(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-fs-write-{}-{tag}-{}",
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
    async fn writes_new_file_with_parents_and_replaces_atomically() {
        let dir = temp_cwd("happy");
        let tool = WriteFileTool;
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "a/b/hello.txt", "content": "héllo\n"}),
            )
            .await
            .expect("write must succeed");
        assert!(!out.is_error);
        assert_eq!(out.content["created"], serde_json::json!(true));
        assert_eq!(out.content["bytes"], serde_json::json!(7));
        assert_eq!(
            std::fs::read_to_string(dir.join("a/b/hello.txt")).expect("read back"),
            "héllo\n"
        );
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "a/b/hello.txt", "content": "second"}),
            )
            .await
            .expect("rewrite must succeed");
        assert_eq!(out.content["created"], serde_json::json!(false));
        assert_eq!(
            std::fs::read_to_string(dir.join("a/b/hello.txt")).expect("read back"),
            "second"
        );
        // No temp files left behind in the target directory.
        let names: Vec<_> = std::fs::read_dir(dir.join("a/b"))
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["hello.txt".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_escape_and_missing_arguments() {
        let dir = temp_cwd("escape");
        let tool = WriteFileTool;
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "../evil.txt", "content": "x"}),
            )
            .await
            .expect_err("escape must fail");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
        let err = tool
            .run(&ctx(&dir), serde_json::json!({"path": "x.txt"}))
            .await
            .expect_err("missing content must fail");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refuses_paths_inside_dot_git() {
        let dir = temp_cwd("dotgit");
        std::fs::create_dir_all(dir.join(".git")).expect("git dir");
        let tool = WriteFileTool;
        for path in [".git/config", ".GIT/config", "sub/.git/hooks/pre-commit"] {
            let err = tool
                .run(
                    &ctx(&dir),
                    serde_json::json!({"path": path, "content": "pwned"}),
                )
                .await
                .expect_err("writing inside .git must fail");
            assert!(
                matches!(err, PrimeCortexError::PermissionDenied(_)),
                "{path} got: {err:?}"
            );
        }
        assert!(!dir.join(".git/config").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_result_carries_self_verifying_preview_and_lines() {
        let dir = temp_cwd("preview");
        let tool = WriteFileTool;
        let content = "first line\nsecond héllo line\nthird\n";
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "a.txt", "content": content}),
            )
            .await
            .expect("write must succeed");
        assert_eq!(out.content["content_preview"], serde_json::json!(content));
        assert_eq!(out.content["lines"], serde_json::json!(3));
        assert_eq!(out.content["binary"], serde_json::json!(false));

        // Over the 240-char cap: first 240 chars plus the cut marker,
        // char-boundary safe on multi-byte content.
        let long = "é".repeat(300);
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "b.txt", "content": long}),
            )
            .await
            .expect("write must succeed");
        let preview = out.content["content_preview"]
            .as_str()
            .expect("preview text");
        assert_eq!(preview.chars().count(), 241, "{preview:?}");
        assert!(preview.ends_with('…'), "{preview:?}");
        assert_eq!(out.content["lines"], serde_json::json!(1));

        // Binary-safe: a NUL byte yields a null preview flagged binary.
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({"path": "c.bin", "content": "a\u{0}b\nline2\n"}),
            )
            .await
            .expect("write must succeed");
        assert_eq!(out.content["content_preview"], serde_json::Value::Null);
        assert_eq!(out.content["binary"], serde_json::json!(true));
        assert_eq!(out.content["lines"], serde_json::json!(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_result_carries_preview_lines_and_edited_region() {
        use super::super::edit::EditFileTool;
        let dir = temp_cwd("editpreview");
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\ndelta\n").expect("fixture");
        let tool = EditFileTool;
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "a.txt", "old_string": "beta", "new_string": "BETA2"
                }),
            )
            .await
            .expect("edit must succeed");
        let expected = "alpha\nBETA2\ngamma\ndelta\n";
        assert_eq!(out.content["content_preview"], serde_json::json!(expected));
        assert_eq!(out.content["lines"], serde_json::json!(4));
        assert_eq!(out.content["binary"], serde_json::json!(false));
        // Edited region = replaced span ±1 line (lines 1..=3 here).
        let region = out.content["edited_region"]
            .as_str()
            .expect("edited region text");
        assert!(region.contains("alpha"), "region:\n{region}");
        assert!(region.contains("BETA2"), "region:\n{region}");
        assert!(region.contains("gamma"), "region:\n{region}");
        assert!(!region.contains("delta"), "region:\n{region}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
