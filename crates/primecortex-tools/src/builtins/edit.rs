//! `fs.edit` — exact text replacements with a uniqueness check.
//!
//! `old_string` must occur exactly once in the file; zero occurrences
//! and ambiguous occurrences are hard errors so a model can never
//! silently patch the wrong location. The write-back is atomic (same
//! tmp+rename path as `fs.write`).

use super::path::{atomic_write, relative_display, required_string, resolve_confined};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};

/// `fs.edit` — replace one unique occurrence of `old_string`.
pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.edit".to_owned(),
            description: "Replace exactly one occurrence of `old_string` with `new_string` in a \
                 workspace file. Fails when the old string occurs zero times or more than once."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file path."},
                    "old_string": {"type": "string", "description": "Exact text to replace (must occur exactly once)."},
                    "new_string": {"type": "string", "description": "Replacement text."}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = required_string(&arguments, "path")?;
        let old_string = required_string(&arguments, "old_string")?;
        let new_string = required_string(&arguments, "new_string")?;
        if old_string.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "fs.edit `old_string` must not be empty".to_owned(),
            ));
        }
        let full = resolve_confined(&ctx.cwd, &path_arg)?;
        let original = tokio::fs::read_to_string(&full).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("fs.edit file not found: {path_arg}"))
            } else {
                PrimeCortexError::Tool(format!("fs.edit {path_arg}: {e}"))
            }
        })?;
        let occurrences = count_overlapping(&original, &old_string);
        match occurrences {
            0 => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "fs.edit: old_string not found in {path_arg}"
                )));
            }
            1 => {}
            n => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "fs.edit: old_string occurs {n} times in {path_arg}; \
                     include more context to make it unique"
                )));
            }
        }
        let edited = original.replacen(&old_string, &new_string, 1);
        atomic_write(&full, edited.as_bytes()).await?;
        let base = std::path::Path::new(&ctx.cwd)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(&ctx.cwd));
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &full),
            "replacements": 1,
            "bytes": edited.len(),
        })))
    }
}

/// Count occurrences of `needle`, including overlapping matches
/// (needle `"aa"` inside `"aaa"` matches at 0 and 1).
fn count_overlapping(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() || needle.len() > haystack.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut start = 0usize;
    // INVARIANT: `start` always advances past a char boundary, so the
    // loop terminates and slices stay valid.
    while start + needle.len() <= haystack.len() {
        let Some(pos) = haystack[start..].find(needle) else {
            break;
        };
        count += 1;
        let found = start + pos;
        let step = haystack[found..].chars().next().map_or(1, |c| c.len_utf8());
        start = found + step;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn temp_cwd(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-fs-edit-{}-{tag}-{}",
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

    #[test]
    fn overlapping_counts_are_exact() {
        assert_eq!(count_overlapping("aaa", "aa"), 2);
        assert_eq!(count_overlapping("ababab", "ab"), 3);
        assert_eq!(count_overlapping("hello", "z"), 0);
        assert_eq!(count_overlapping("one one", "one"), 2);
    }

    #[tokio::test]
    async fn replaces_unique_occurrence_only() {
        let dir = temp_cwd("unique");
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").expect("fixture");
        let tool = EditFileTool;
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "a.txt", "old_string": "beta", "new_string": "BETA"
                }),
            )
            .await
            .expect("unique edit must succeed");
        assert!(!out.is_error);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "alpha\nBETA\ngamma\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_zero_and_multiple_hits_without_touching_file() {
        let dir = temp_cwd("ambiguous");
        std::fs::write(dir.join("a.txt"), "dup\ndup\nonly\n").expect("fixture");
        let tool = EditFileTool;
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "a.txt", "old_string": "missing", "new_string": "x"
                }),
            )
            .await
            .expect_err("zero hits must fail");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "a.txt", "old_string": "dup", "new_string": "x"
                }),
            )
            .await
            .expect_err("multiple hits must fail");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "dup\ndup\nonly\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_missing_file_and_escape() {
        let dir = temp_cwd("missing");
        let tool = EditFileTool;
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "nope.txt", "old_string": "a", "new_string": "b"
                }),
            )
            .await
            .expect_err("missing file must fail");
        assert!(matches!(err, PrimeCortexError::NotFound(_)));
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "../x.txt", "old_string": "a", "new_string": "b"
                }),
            )
            .await
            .expect_err("escape must fail");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
