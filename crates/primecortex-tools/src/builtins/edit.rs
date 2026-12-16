//! `fs.edit` — exact text replacements with a uniqueness check.
//!
//! `old_string` must occur exactly once in the file; zero occurrences
//! and ambiguous occurrences are hard errors so a model can never
//! silently patch the wrong location. The write-back is atomic (same
//! tmp+rename path as `fs.write`).

use super::path::{
    atomic_write, optional_bool, relative_display, required_string, resolve_confined_no_git,
};
use super::write_preview::{content_preview, count_lines, edited_region, is_binary_content};

/// Hard cap on the file size `fs.edit` reads into memory (same
/// 16 MiB order as `fs.read`'s metadata gate), checked before any
/// read so an arbitrarily large workspace file cannot OOM the tool.
const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};

/// `fs.edit` — replace one unique occurrence of `old_string` (or atomic batch `edits`).
pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.edit".to_owned(),
            description: "Edit a workspace file atomically. Pass `old_string` + `new_string` \
                 (unique match, or `replace_all: true`) OR an atomic `edits` list of \
                 `{old_string, new_string}` patches applied in sequence. Falls back to unique \
                 trimmed-line indentation matching when an exact match is missing. The result \
                 carries `content_preview` (first ≤240 chars of the real file content after \
                 the edit), `lines`, and `edited_region` (the replaced span ±1 line), so no \
                 follow-up read is needed to verify the edit."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file path."},
                    "old_string": {"type": "string", "description": "Exact text to replace (must occur once unless replace_all=true)."},
                    "new_string": {"type": "string", "description": "Replacement text."},
                    "replace_all": {"type": "boolean", "description": "Replace every exact occurrence of old_string (default: false)."},
                    "edits": {
                        "type": "array",
                        "description": "Atomic sequence of {old_string, new_string} replacements.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": {"type": "string"},
                                "new_string": {"type": "string"}
                            },
                            "required": ["old_string", "new_string"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = required_string(&arguments, "path")?;
        let replace_all = optional_bool(&arguments, "replace_all", false)?;

        let mut patches: Vec<(String, String)> = Vec::new();
        if let Some(edits) = arguments.get("edits").and_then(|v| v.as_array()) {
            if arguments.get("old_string").is_some() || arguments.get("new_string").is_some() {
                return Err(PrimeCortexError::InvalidInput(
                    "fs.edit: specify either `edits` or `old_string`/`new_string`, not both"
                        .to_owned(),
                ));
            }
            if edits.is_empty() {
                return Err(PrimeCortexError::InvalidInput(
                    "fs.edit `edits` must not be empty".to_owned(),
                ));
            }
            for (idx, e) in edits.iter().enumerate() {
                let old = e
                    .get("old_string")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(format!(
                            "fs.edit edits[{idx}] missing `old_string`"
                        ))
                    })?
                    .to_owned();
                let new = e
                    .get("new_string")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(format!(
                            "fs.edit edits[{idx}] missing `new_string`"
                        ))
                    })?
                    .to_owned();
                if old.is_empty() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "fs.edit edits[{idx}] `old_string` must not be empty"
                    )));
                }
                patches.push((old, new));
            }
        } else {
            let old_string = required_string(&arguments, "old_string")?;
            let new_string = required_string(&arguments, "new_string")?;
            if old_string.is_empty() {
                return Err(PrimeCortexError::InvalidInput(
                    "fs.edit `old_string` must not be empty".to_owned(),
                ));
            }
            patches.push((old_string, new_string));
        }

        let full = resolve_confined_no_git(&ctx.cwd, &path_arg)?;
        let meta = tokio::fs::metadata(&full).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("fs.edit file not found: {path_arg}"))
            } else {
                PrimeCortexError::Tool(format!("fs.edit {path_arg}: {e}"))
            }
        })?;
        if meta.len() > MAX_EDIT_FILE_BYTES {
            return Err(PrimeCortexError::InvalidInput(format!(
                "fs.edit {path_arg}: file is {} bytes, over the {MAX_EDIT_FILE_BYTES}-byte cap; \
                 refusing to read it into memory",
                meta.len()
            )));
        }
        let original = tokio::fs::read_to_string(&full).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("fs.edit file not found: {path_arg}"))
            } else {
                PrimeCortexError::Tool(format!("fs.edit {path_arg}: {e}"))
            }
        })?;

        let mut current = original.clone();
        let mut total_replacements = 0usize;
        for (old_string, new_string) in &patches {
            let (next, replaced) =
                apply_one_edit(&current, old_string, new_string, replace_all, &path_arg)?;
            current = next;
            total_replacements += replaced;
        }

        atomic_write(&full, current.as_bytes()).await?;
        let base = std::path::Path::new(&ctx.cwd)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(&ctx.cwd));
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &full),
            "replacements": total_replacements,
            "bytes": current.len(),
            "content_preview": content_preview(current.as_bytes()),
            "lines": count_lines(current.as_bytes()),
            "binary": is_binary_content(current.as_bytes()),
            "edited_region": edited_region(&original, &current),
        })))
    }
}

fn apply_one_edit(
    source: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    path_arg: &str,
) -> Result<(String, usize)> {
    let occurrences = count_overlapping(source, old_string);
    if replace_all {
        if occurrences == 0 {
            return Err(PrimeCortexError::InvalidInput(format!(
                "fs.edit: old_string not found in {path_arg}"
            )));
        }
        return Ok((source.replace(old_string, new_string), occurrences));
    }
    match occurrences {
        1 => Ok((source.replacen(old_string, new_string, 1), 1)),
        0 => {
            if let Some(edited) = replace_unique_trimmed_lines(source, old_string, new_string) {
                Ok((edited, 1))
            } else {
                Err(PrimeCortexError::InvalidInput(format!(
                    "fs.edit: old_string not found in {path_arg}"
                )))
            }
        }
        n => Err(PrimeCortexError::InvalidInput(format!(
            "fs.edit: old_string occurs {n} times in {path_arg}; \
             include more context to make it unique"
        ))),
    }
}

/// Safe fallback: match multi-line or single-line blocks by per-line trimmed
/// content ONLY when there is strictly 1 match in the file.
fn replace_unique_trimmed_lines(
    source: &str,
    old_string: &str,
    new_string: &str,
) -> Option<String> {
    let needle_lines: Vec<&str> = old_string.lines().map(str::trim).collect();
    if needle_lines.is_empty() || needle_lines.iter().all(|l| l.is_empty()) {
        return None;
    }
    let src_spans = line_byte_spans(source);
    if needle_lines.len() > src_spans.len() {
        return None;
    }
    let mut match_span: Option<(usize, usize)> = None;
    for i in 0..=(src_spans.len() - needle_lines.len()) {
        let all_match = (0..needle_lines.len()).all(|k| {
            let (s, e) = src_spans[i + k];
            // SAFETY-UTF8: `[s, e)` is a `split_inclusive` line of `source`.
            #[allow(clippy::string_slice)]
            let line_slice = &source[s..e];
            line_slice.trim_end_matches(['\r', '\n']).trim() == needle_lines[k]
        });
        if all_match {
            if match_span.is_some() {
                return None; // ambiguous trimmed match
            }
            let start = src_spans[i].0;
            let end_raw = src_spans[i + needle_lines.len() - 1].1;
            // SAFETY-UTF8: `[start, end_raw)` spans whole lines of
            // `source` (see `line_byte_spans`).
            #[allow(clippy::string_slice)]
            let end_trimmed = source[start..end_raw].trim_end_matches(['\r', '\n']).len() + start;
            let trailing = if old_string.ends_with('\n') {
                end_raw
            } else {
                end_trimmed
            };
            match_span = Some((start, trailing));
        }
    }
    let (start, end) = match_span?;
    let mut out = String::with_capacity(source.len() + new_string.len());
    // SAFETY-UTF8: `start`/`end` are line-span boundaries of `source`.
    #[allow(clippy::string_slice)]
    let (before, after) = (&source[..start], &source[end..]);
    out.push_str(before);
    out.push_str(new_string);
    out.push_str(after);
    Some(out)
}

fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut pos = 0usize;
    for part in text.split_inclusive('\n') {
        spans.push((pos, pos + part.len()));
        pos += part.len();
    }
    spans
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
        // SAFETY-UTF8: `start` is a boundary by the loop invariant.
        #[allow(clippy::string_slice)]
        let window = &haystack[start..];
        let Some(pos) = window.find(needle) else {
            break;
        };
        count += 1;
        let found = start + pos;
        // SAFETY-UTF8: `found` is a boundary (match start per `find`).
        #[allow(clippy::string_slice)]
        let found_slice = &haystack[found..];
        let step = found_slice.chars().next().map_or(1, |c| c.len_utf8());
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

    #[tokio::test]
    async fn supports_atomic_batch_edits_replace_all_and_trimmed_fallback() {
        let dir = temp_cwd("batch");
        std::fs::write(
            dir.join("code.rs"),
            "fn main() {\n    let x = 1;\n    let y = 1;\n}\n",
        )
        .expect("fixture");
        let tool = EditFileTool;

        // Batch edits apply atomically in sequence.
        let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "code.rs",
                    "edits": [
                        {"old_string": "let x = 1;", "new_string": "let x = 2;"},
                        {"old_string": "let y = 1;", "new_string": "let y = 3;"}
                    ]
                }),
            )
            .await
            .expect("batch edit succeeds");
        assert_eq!(out.content["replacements"], serde_json::json!(2));

        // Unique trimmed-line indentation fallback when indent differs.
        let out2 = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "code.rs",
                    "old_string": "let x = 2;",
                    "new_string": "    let x = 42;"
                }),
            )
            .await
            .expect("trimmed fallback succeeds");
        assert_eq!(out2.content["replacements"], serde_json::json!(1));
        assert!(
            std::fs::read_to_string(dir.join("code.rs"))
                .unwrap()
                .contains("    let x = 42;")
        );

        // replace_all replaces every exact occurrence.
        std::fs::write(dir.join("dup.txt"), "foo bar foo baz foo\n").expect("fixture");
        let out3 = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "dup.txt",
                    "old_string": "foo",
                    "new_string": "qux",
                    "replace_all": true
                }),
            )
            .await
            .expect("replace_all succeeds");
        assert_eq!(out3.content["replacements"], serde_json::json!(3));
        assert_eq!(
            std::fs::read_to_string(dir.join("dup.txt")).unwrap(),
            "qux bar qux baz qux\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refuses_git_paths_and_oversized_files() {
        let dir = temp_cwd("dotgit");
        std::fs::create_dir_all(dir.join(".git")).expect("git dir");
        std::fs::write(dir.join(".git/config"), "token = x\n").expect("fixture");
        let tool = EditFileTool;
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": ".git/config", "old_string": "token", "new_string": "pwned"
                }),
            )
            .await
            .expect_err("editing inside .git must fail");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "got: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/config")).expect("read back"),
            "token = x\n"
        );

        // TOOLS-8: a sparse over-cap file is refused by metadata
        // before any read (the error names the cap, not a miss).
        let big = std::fs::File::create(dir.join("big.txt")).expect("big file");
        big.set_len(17 * 1024 * 1024).expect("sparse len");
        drop(big);
        let err = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "path": "big.txt", "old_string": "x", "new_string": "y"
                }),
            )
            .await
            .expect_err("over-cap edit must fail");
        assert!(
            err.to_string().contains("cap"),
            "oversized refusal must name the cap, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
