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

/// Default line limit for `fs.read` when a file exceeds this line count or
/// when `offset`/`limit` is passed (keeps giant files from flooding context).
const DEFAULT_READ_LINE_LIMIT: usize = 400;
/// Hard cap on lines returned by one `fs.read` call.
const MAX_READ_LINE_LIMIT: usize = 2_000;
/// Hard byte cap per `fs.read` payload (64 KiB).
const MAX_READ_BYTES: usize = 64 * 1024;
/// Hard cap on the size of a file `fs.read` will open at all (16 MiB),
/// checked via metadata before reading so an oversized file is refused
/// without loading it into memory.
const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Result of one streamed line-window read.
struct ReadWindow {
    /// Collected line text (at most `MAX_READ_BYTES`, char-boundary safe).
    content: String,
    /// Total lines in the file (counted while streaming).
    total_lines: usize,
    /// Lines collected into `content`.
    taken_lines: usize,
    /// Whether collection stopped early (byte cap) even at EOF.
    capped: bool,
}

/// Stream `full`, collecting only lines `[start_idx, start_idx+limit)`
/// subject to the `MAX_READ_BYTES` window cap, and counting total
/// lines. Memory stays bounded by one stored line (<= `MAX_READ_BYTES`)
/// plus the collected window: a single huge line is stored truncated
/// (rest scanned past) instead of being loaded whole.
async fn read_line_window(
    full: &Path,
    display_path: &str,
    start_idx: usize,
    limit: usize,
) -> Result<ReadWindow> {
    use tokio::io::AsyncReadExt as _;
    let mut file = tokio::fs::File::open(full)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("fs.read {display_path}: {e}")))?;
    let io_err = |e: std::io::Error| PrimeCortexError::Tool(format!("fs.read {display_path}: {e}"));
    let mut content = String::new();
    let mut total_lines = 0usize;
    let mut taken_lines = 0usize;
    let mut capped = false;
    let mut stop_collecting = false;
    // Current line: stored bytes (capped) + full byte count seen.
    let mut cur: Vec<u8> = Vec::new();
    let mut cur_len = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).await.map_err(io_err)?;
        if n == 0 {
            break;
        }
        for &byte in &buf[..n] {
            if cur.len() < MAX_READ_BYTES {
                cur.push(byte);
            }
            cur_len += 1;
            if byte == b'\n' {
                total_lines += 1;
                let idx = total_lines - 1;
                if !stop_collecting && idx >= start_idx && taken_lines < limit {
                    if !content.is_empty() && content.len() + cur_len > MAX_READ_BYTES {
                        stop_collecting = true;
                        capped = true;
                    } else {
                        let text = line_bytes_to_string(&cur, cur_len, display_path)?;
                        content.push_str(&text);
                        taken_lines += 1;
                        if cur_len > MAX_READ_BYTES {
                            capped = true;
                            stop_collecting = true;
                        }
                    }
                }
                cur.clear();
                cur_len = 0;
            }
        }
    }
    if cur_len > 0 {
        total_lines += 1;
        let idx = total_lines - 1;
        if !stop_collecting && idx >= start_idx && taken_lines < limit {
            if !content.is_empty() && content.len() + cur_len > MAX_READ_BYTES {
                capped = true;
            } else {
                let text = line_bytes_to_string(&cur, cur_len, display_path)?;
                content.push_str(&text);
                taken_lines += 1;
                if cur_len > MAX_READ_BYTES {
                    capped = true;
                }
            }
        }
    }
    Ok(ReadWindow {
        content,
        total_lines,
        taken_lines,
        capped,
    })
}

/// Convert one stored line (possibly truncated at `MAX_READ_BYTES`)
/// to a String, trimming an incomplete trailing UTF-8 sequence only
/// when the line was truncated; invalid UTF-8 in a complete line is
/// an error (matching the old whole-file `read_to_string`).
fn line_bytes_to_string(bytes: &[u8], full_len: usize, display_path: &str) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(s.to_owned()),
        Err(_) if full_len > MAX_READ_BYTES => {
            let mut end = bytes.len();
            while end > 0 && std::str::from_utf8(&bytes[..end]).is_err() {
                end -= 1;
            }
            Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
        }
        Err(_) => Err(PrimeCortexError::Tool(format!(
            "fs.read {display_path}: file is not valid UTF-8"
        ))),
    }
}

/// `fs.read` — read a UTF-8 text file (or line range) inside the workspace.
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.read".to_owned(),
            description: "Read a UTF-8 text file inside the workspace. Supports optional 1-based \
                 `offset` (start line) and `limit` (max lines, default 400, max 2000) to read \
                 large files incrementally without wasting context tokens."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file path."},
                    "offset": {"type": "integer", "description": "1-based starting line number (default: 1)."},
                    "limit": {"type": "integer", "description": "Maximum lines to return (default: 400 when bounded, max: 2000)."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path = required_string(&arguments, "path")?;
        let req_offset = optional_usize(&arguments, "offset")?;
        let req_limit = optional_usize(&arguments, "limit")?;
        let full = resolve_confined(&ctx.cwd, &path)?;
        // Metadata size check before reading anything: oversized
        // files are refused without loading them into memory.
        let meta = tokio::fs::metadata(&full)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("fs.read {path}: {e}")))?;
        if !meta.is_file() {
            return Err(PrimeCortexError::Tool(format!(
                "fs.read {path}: not a regular file"
            )));
        }
        if meta.len() > MAX_READ_FILE_BYTES {
            return Err(PrimeCortexError::InvalidInput(format!(
                "fs.read {path}: file is {} bytes, over the {MAX_READ_FILE_BYTES}-byte cap; \
                 refusing to read it into memory",
                meta.len()
            )));
        }
        // Offset/limit validation after the file checks, matching the
        // historical error precedence (a missing file reports the
        // missing-file error even with offset=0).
        if req_offset == Some(0) {
            return Err(PrimeCortexError::InvalidInput(
                "fs.read `offset` is 1-based and must be >= 1".to_owned(),
            ));
        }
        if req_limit == Some(0) {
            return Err(PrimeCortexError::InvalidInput(
                "fs.read `limit` must be >= 1".to_owned(),
            ));
        }
        let start_line = req_offset.unwrap_or(1);
        let start_idx = start_line.saturating_sub(1);
        let limit = req_limit
            .unwrap_or(DEFAULT_READ_LINE_LIMIT)
            .clamp(1, MAX_READ_LINE_LIMIT);
        let window = read_line_window(&full, &path, start_idx, limit).await?;
        let total_lines = window.total_lines;
        let sliced = window.content;
        // Fast path: small files requested without explicit range return exact text
        // (100% backwards-compatible with every existing caller).
        if req_offset.is_none()
            && req_limit.is_none()
            && total_lines <= DEFAULT_READ_LINE_LIMIT
            && !window.capped
        {
            return Ok(ToolOutput::ok(serde_json::json!({
                "path": path,
                "content": sliced,
                "total_lines": total_lines,
                "truncated": false,
            })));
        }
        if start_idx >= total_lines && total_lines > 0 {
            return Ok(ToolOutput::ok(serde_json::json!({
                "path": path,
                "content": "",
                "start_line": start_line,
                "end_line": total_lines,
                "total_lines": total_lines,
                "truncated": false,
            })));
        }
        let taken_lines = window.taken_lines;
        let end_line = if taken_lines == 0 {
            start_line.saturating_sub(1)
        } else {
            start_line + taken_lines - 1
        };
        let truncated = end_line < total_lines || window.capped;
        let mut payload = serde_json::json!({
            "path": path,
            "content": sliced,
            "start_line": start_line,
            "end_line": end_line,
            "total_lines": total_lines,
            "truncated": truncated,
        });
        if truncated && end_line < total_lines {
            payload["next_offset"] = serde_json::json!(end_line + 1);
        }
        Ok(ToolOutput::ok(payload))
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
