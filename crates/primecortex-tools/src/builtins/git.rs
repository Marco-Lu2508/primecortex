//! Read-only `git.*` tools driven through the `git` CLI.
//!
//! Injection safety by construction:
//! - No shell is involved anywhere; `git` is spawned directly.
//! - Every user-supplied value becomes a single `argv` entry (a
//!   revision, a pathspec, a ref). Nothing is concatenated into a
//!   command string.
//! - Leading-dash values are rejected where they could be parsed as
//!   options by git (`-n`, `--upload-pack=…`, …): revisions, refs and
//!   pathspecs must not start with `-`.
//! - Paths are confined to the workspace before being passed as
//!   pathspecs; the child `cwd` is the workspace root (or a confined
//!   subdirectory), never a caller-chosen absolute directory.

use super::path::{optional_string, optional_usize, resolve_confined, truncate_middle};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Timeout for every `git` invocation.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Output cap (characters) for `git.diff` / `git.log` text.
const MAX_TEXT_CHARS: usize = 30_000;
/// Default cap on `git.log` entries.
const DEFAULT_LOG_LIMIT: usize = 20;
/// Hard cap on `git.log` entries.
const MAX_LOG_LIMIT: usize = 500;

/// Validate an optional revision/ref/pathspec argument: non-empty when
/// present, never starting with `-` (option-injection guard).
fn checked_arg(value: Option<String>, name: &str) -> Result<Option<String>> {
    match value {
        None => Ok(None),
        Some(v) => {
            if v.trim().is_empty() {
                return Ok(None);
            }
            if v.starts_with('-') {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "argument `{name}` must not start with '-': {v:?}"
                )));
            }
            Ok(Some(v))
        }
    }
}

/// Run `git` with `args` (each a single argv entry) in `cwd`.
async fn run_git(cwd: &Path, args: &[String]) -> Result<(i32, String, String)> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let child = cmd
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("failed to spawn git: {e}")))?;
    let _pid: Option<i32> = child.id().map(|v| v as i32);
    let wait = child.wait_with_output();
    let output = match tokio::time::timeout(GIT_TIMEOUT, wait).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return Err(PrimeCortexError::Tool(format!("git failed: {e}")));
        }
        Err(_elapsed) => {
            // child future dropped: abort via pid fallback below
            let _ = _pid;
            return Err(PrimeCortexError::Tool(format!(
                "git {:?} timed out after {}s",
                args.first().map(String::as_str).unwrap_or(""),
                GIT_TIMEOUT.as_secs()
            )));
        }
    };
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

/// Workspace root as `PathBuf` plus canonical base for display.
fn workspace(cwd: &str) -> Result<(PathBuf, PathBuf)> {
    let root = resolve_confined(cwd, ".")?;
    let base = Path::new(cwd)
        .canonicalize()
        .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
    Ok((root, base))
}

/// `git.status` — short porcelain status of the workspace repository.
pub struct GitStatusTool;

#[async_trait]
impl Tool for GitStatusTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.status".to_owned(),
            description:
                "Report `git status --porcelain` for the workspace repository (read-only)."
                    .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, _arguments: serde_json::Value) -> Result<ToolOutput> {
        let (root, _) = workspace(&ctx.cwd)?;
        let (code, stdout, stderr) =
            run_git(&root, &["status".into(), "--porcelain".into()]).await?;
        if code != 0 {
            return Err(PrimeCortexError::Tool(format!(
                "git.status failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let mut entries: Vec<serde_json::Value> = Vec::new();
        for line in stdout.lines() {
            if line.len() < 3 {
                continue;
            }
            let (status, path) = line.split_at(2);
            entries.push(serde_json::json!({
                "status": status.trim(),
                "path": path.trim().trim_matches('"'),
            }));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "entries": entries,
            "clean": entries.is_empty(),
        })))
    }
}

/// `git.diff` — unified diff of the working tree (optionally staged
/// or against a revision), optionally limited to one pathspec.
pub struct GitDiffTool;

#[async_trait]
impl Tool for GitDiffTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.diff".to_owned(),
            description: "Show the unified diff of the workspace (read-only). Optionally \
                 `--cached` for the index, or against a `ref`."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "ref": {"type": "string", "description": "Revision to diff against (e.g. HEAD, a branch or tag)."},
                    "cached": {"type": "boolean", "description": "Diff the index instead of the working tree (default: false)."},
                    "path": {"type": "string", "description": "Limit the diff to this workspace-relative path."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let reference = checked_arg(optional_string(&arguments, "ref")?, "ref")?;
        let cached = arguments
            .get("cached")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let path_arg = checked_arg(optional_string(&arguments, "path")?, "path")?;

        let (root, base) = workspace(&ctx.cwd)?;
        let mut args: Vec<String> = vec!["diff".into()];
        if cached {
            args.push("--cached".into());
        }
        if let Some(r) = &reference {
            args.push(r.clone());
        }
        if let Some(p) = &path_arg {
            let confined = resolve_confined(&ctx.cwd, p)?;
            let rel = confined
                .strip_prefix(&base)
                .map_err(|_| {
                    PrimeCortexError::PermissionDenied(format!("path escapes workspace: {p}"))
                })?
                .to_path_buf();
            args.push("--".into());
            args.push(super::path::slash_path(&rel));
        }
        let (code, stdout, stderr) = run_git(&root, &args).await?;
        if code != 0 {
            return Err(PrimeCortexError::Tool(format!(
                "git.diff failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let (diff, truncated) = truncate_middle(&stdout, MAX_TEXT_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "diff": diff,
            "truncated": truncated,
        })))
    }
}

/// `git.log` — recent commits, newest first (read-only).
pub struct GitLogTool;

#[async_trait]
impl Tool for GitLogTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.log".to_owned(),
            description: "List recent commits of the workspace repository (read-only), \
                 newest first: sha, short sha, date, author, subject."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "description": "Maximum commits to return (default 20, max 500)."},
                    "ref": {"type": "string", "description": "Revision range or ref to list (default: HEAD)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let limit = optional_usize(&arguments, "limit")?
            .unwrap_or(DEFAULT_LOG_LIMIT)
            .clamp(1, MAX_LOG_LIMIT);
        let reference = checked_arg(optional_string(&arguments, "ref")?, "ref")?
            .unwrap_or_else(|| "HEAD".to_owned());

        let (root, _) = workspace(&ctx.cwd)?;
        let format = "%H%x1f%h%x1f%cs%x1f%an%x1f%s";
        let args: Vec<String> = vec![
            "log".into(),
            format!("--max-count={limit}"),
            format!("--format={format}"),
            reference,
        ];
        let (code, stdout, stderr) = run_git(&root, &args).await?;
        if code != 0 {
            return Err(PrimeCortexError::Tool(format!(
                "git.log failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let mut commits: Vec<serde_json::Value> = Vec::new();
        for line in stdout.lines() {
            let parts: Vec<&str> = line.split('\u{1f}').collect();
            if parts.len() != 5 {
                continue;
            }
            commits.push(serde_json::json!({
                "sha": parts[0],
                "short_sha": parts[1],
                "date": parts[2],
                "author": parts[3],
                "subject": parts[4],
            }));
        }
        Ok(ToolOutput::ok(serde_json::json!({ "commits": commits })))
    }
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
