//! `fs.read`, `fs.ls` and `fs.grep` — read-only, cwd-confined.
//!
//! `fs.grep` is recursive, respects `.gitignore` coarsely (see
//! `walk.rs`), skips binary files, and caps both the number of matches
//! and the length of returned lines so a huge tree can never flood the
//! model context.

use super::grep_match::{build_matcher, is_probably_binary, matcher_matches};
use super::path::{
    optional_bool, optional_string, optional_usize, relative_display, required_string,
    resolve_confined, slash_path, truncate_line,
};
use super::walk::{WalkOptions, walk};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;

/// Default cap on grep matches returned.
const DEFAULT_GREP_LIMIT: usize = 100;
/// Hard cap on grep matches returned regardless of the request.
const MAX_GREP_LIMIT: usize = 1_000;
/// Default cap on each returned grep line (characters).
const DEFAULT_LINE_LIMIT: usize = 300;
/// Hard cap on each returned grep line (characters).
const MAX_LINE_LIMIT: usize = 2_000;
/// Files larger than this are skipped by `fs.grep`.
const MAX_GREP_BYTES: u64 = 2 * 1024 * 1024;
/// Default cap on `fs.ls` entries.
const DEFAULT_LS_LIMIT: usize = 500;
/// Hard cap on `fs.ls` entries.
const MAX_LS_LIMIT: usize = 5_000;

/// `fs.read` — read a UTF-8 text file inside the workspace.
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.read".to_owned(),
            description: "Read a UTF-8 text file inside the workspace.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path = required_string(&arguments, "path")?;
        let full = resolve_confined(&ctx.cwd, &path)?;
        let text = tokio::fs::read_to_string(&full)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("fs.read {path}: {e}")))?;
        Ok(ToolOutput::ok(
            serde_json::json!({"path": path, "content": text}),
        ))
    }
}

/// `fs.ls` — list a directory inside the workspace (recursive).
pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.ls".to_owned(),
            description: "List files and directories inside the workspace, recursively. \
                 Directories end with `/`. Hidden files are included; `.git` is skipped."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory to list (default: workspace root)."},
                    "recursive": {"type": "boolean", "description": "Recurse into subdirectories (default: true)."},
                    "limit": {"type": "integer", "description": "Maximum entries to return."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = optional_string(&arguments, "path")?.unwrap_or_else(|| ".".to_owned());
        let recursive = optional_bool(&arguments, "recursive", true)?;
        let limit = optional_usize(&arguments, "limit")?
            .unwrap_or(DEFAULT_LS_LIMIT)
            .min(MAX_LS_LIMIT);
        if limit == 0 {
            return Err(PrimeCortexError::InvalidInput(
                "fs.ls `limit` must be at least 1".to_owned(),
            ));
        }
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        let root = resolve_confined(&ctx.cwd, &path_arg)?;
        let meta = tokio::fs::metadata(&root).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("fs.ls path not found: {path_arg}"))
            } else {
                PrimeCortexError::Tool(format!("fs.ls {path_arg}: {e}"))
            }
        })?;
        let mut entries: Vec<serde_json::Value> = Vec::new();
        if meta.is_file() {
            entries.push(serde_json::json!({
                "path": relative_display(&base, &root),
                "type": "file",
            }));
        } else if recursive {
            // Walk the requested subtree; display stays workspace-relative.
            let walked = walk(
                &root,
                WalkOptions {
                    skip_hidden: false,
                    files_only: false,
                    max_entries: limit + 1,
                },
            );
            for entry in walked.iter().take(limit) {
                let display = slash_path(entry.path.strip_prefix(&base).unwrap_or(&entry.path));
                entries.push(serde_json::json!({
                    "path": if entry.is_dir { format!("{display}/") } else { display },
                    "type": if entry.is_dir { "directory" } else { "file" },
                }));
            }
            let truncated = walked.len() > limit;
            return Ok(ToolOutput::ok(serde_json::json!({
                "path": relative_display(&base, &root),
                "entries": entries,
                "truncated": truncated,
            })));
        } else {
            let mut read = tokio::fs::read_dir(&root).await?;
            let mut names: Vec<_> = Vec::new();
            while let Some(entry) = read.next_entry().await? {
                if entry.file_name().to_string_lossy() == ".git" {
                    continue;
                }
                names.push(entry);
            }
            names.sort_by_key(|e| e.file_name());
            let total = names.len();
            for entry in names.into_iter().take(limit) {
                let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
                let display = relative_display(&base, &entry.path());
                entries.push(serde_json::json!({
                    "path": if is_dir { format!("{display}/") } else { display },
                    "type": if is_dir { "directory" } else { "file" },
                }));
            }
            return Ok(ToolOutput::ok(serde_json::json!({
                "path": relative_display(&base, &root),
                "entries": entries,
                "truncated": total > limit,
            })));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &root),
            "entries": entries,
            "truncated": false,
        })))
    }
}

/// `fs.grep` — recursive literal/regex search inside the workspace.
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.grep".to_owned(),
            description: "Search text files recursively inside the workspace for `pattern`. \
                 Respects .gitignore coarsely, skips binary files, caps matches and \
                 line length. Use `literal: true` for a plain substring search."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regex pattern, or literal substring when `literal` is true."},
                    "path": {"type": "string", "description": "File or directory to search (default: workspace root)."},
                    "literal": {"type": "boolean", "description": "Treat the pattern as a literal substring (default: false)."},
                    "case_insensitive": {"type": "boolean", "description": "Case-insensitive match (default: false)."},
                    "limit": {"type": "integer", "description": "Maximum matches to return."},
                    "max_line_length": {"type": "integer", "description": "Maximum characters per returned line."}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let pattern = required_string(&arguments, "pattern")?;
        if pattern.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "fs.grep `pattern` must not be empty".to_owned(),
            ));
        }
        let path_arg = optional_string(&arguments, "path")?.unwrap_or_else(|| ".".to_owned());
        let literal = optional_bool(&arguments, "literal", false)?;
        let case_insensitive = optional_bool(&arguments, "case_insensitive", false)?;
        let limit = optional_usize(&arguments, "limit")?
            .unwrap_or(DEFAULT_GREP_LIMIT)
            .clamp(1, MAX_GREP_LIMIT);
        let max_line = optional_usize(&arguments, "max_line_length")?
            .unwrap_or(DEFAULT_LINE_LIMIT)
            .clamp(1, MAX_LINE_LIMIT);

        let matcher = build_matcher(&pattern, literal, case_insensitive)?;
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        let root = resolve_confined(&ctx.cwd, &path_arg)?;
        let meta = tokio::fs::metadata(&root).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("fs.grep path not found: {path_arg}"))
            } else {
                PrimeCortexError::Tool(format!("fs.grep {path_arg}: {e}"))
            }
        })?;

        let files: Vec<std::path::PathBuf> = if meta.is_file() {
            vec![root.clone()]
        } else {
            walk(
                &root,
                WalkOptions {
                    files_only: true,
                    ..WalkOptions::search()
                },
            )
            .into_iter()
            .map(|e| e.path)
            .collect()
        };

        let mut matches: Vec<serde_json::Value> = Vec::new();
        let mut truncated = false;
        'outer: for file in &files {
            let Ok(size) = std::fs::metadata(file).map(|m| m.len()) else {
                continue;
            };
            if size > MAX_GREP_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(file) else {
                continue;
            };
            if is_probably_binary(&bytes) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (idx, line) in text.lines().enumerate() {
                if matcher_matches(&matcher, line) {
                    if matches.len() >= limit {
                        truncated = true;
                        break 'outer;
                    }
                    matches.push(serde_json::json!({
                        "path": relative_display(&base, file),
                        "line": idx + 1,
                        "text": truncate_line(line, max_line),
                    }));
                }
            }
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "pattern": pattern,
            "path": relative_display(&base, &root),
            "matches": matches,
            "truncated": truncated,
        })))
    }
}

#[cfg(test)]
#[path = "fs_tests.rs"]
mod tests;
