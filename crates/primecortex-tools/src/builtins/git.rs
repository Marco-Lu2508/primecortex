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

use super::path::{
    optional_bool, optional_string, optional_usize, required_string, resolve_confined,
    truncate_middle,
};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Timeout for every `git` invocation.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Retained-output cap per stream for `git` output (bounded during
/// reading via `proc::run_capped`; diffs/status/logs are truncated
/// for display far below this).
const GIT_MAX_BYTES_PER_STREAM: usize = 4 * 1024 * 1024;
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
///
/// Hardening (repo config must never become a code channel):
/// - `env_clear` + minimal allowlist: `PATH` (interpreter lookup),
///   `HOME` pinned to the workspace `cwd` (never the operator's
///   real home), `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_NOSYSTEM=1`.
///   Parent `GIT_DIR`/`GIT_WORK_TREE`/`GIT_EXTERNAL_DIFF`/`LD_*`/
///   secret-bearing variables never reach the child (or any hook /
///   filter git might still spawn).
/// - `-c` overrides precede every subcommand and outrank all config
///   files: `core.fsmonitor=` and `diff.external=` blank the two
///   config-driven command channels (`diff` additionally gets
///   `--no-ext-diff` and `--no-textconv`, see below),
///   `core.hooksPath=/dev/null` neutralizes repo hooks (including
///   for `git.commit`), `core.pager=cat` disables pagers,
///   `commit.gpgsign=false` plus blanked `gpg.program`/
///   `gpg.ssh.program` keep repo `commit.gpgsign` config from
///   running a repo-chosen signing program, and blanked
///   `credential.helper`/`core.sshCommand`/`core.askPass` remove
///   the remaining config-driven command channels.
/// - `GIT_CONFIG_GLOBAL=/dev/null` (with `GIT_CONFIG_NOSYSTEM=1`):
///   a checked-in `<ws>/.gitconfig` must not act as the global
///   config (HOME is pinned to the workspace, see below), so only
///   the repo-local config remains — and it is overridden above.
/// - Own process group + `kill_on_drop`: a timeout kills the whole
///   group (git plus any fsmonitor/hook grandchildren), and a
///   dropped/cancelled future kills the leader.
async fn run_git(cwd: &Path, args: &[String]) -> Result<(i32, String, String)> {
    const GIT_CONFIG_OVERRIDES: &[&str] = &[
        "-c",
        "core.fsmonitor=",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "diff.external=",
        "-c",
        "core.pager=cat",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "gpg.program=",
        "-c",
        "gpg.ssh.program=",
        "-c",
        "credential.helper=",
        "-c",
        "core.sshCommand=",
        "-c",
        "core.askPass=",
    ];
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(GIT_CONFIG_OVERRIDES);
    // `-c diff.external=` alone is NOT a disable: git then tries to
    // run the empty string as the external-diff command and dies.
    // `--no-ext-diff` directly behind the `diff` subcommand wins over
    // both the repo config and the empty override — verified against
    // a poisoned scratch repo — so poisoned `diff.external` can
    // neither execute nor break the diff.
    if args.first().map(String::as_str) == Some("diff") {
        cmd.arg("diff")
            .arg("--no-ext-diff")
            .arg("--no-textconv")
            .args(&args[1..]);
    } else {
        cmd.args(args);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("HOME", cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    let capped = match super::proc::run_capped(
        cmd,
        super::proc::CapConfig::with_max_bytes(GIT_TIMEOUT, GIT_MAX_BYTES_PER_STREAM),
    )
    .await
    {
        Ok(capped) => capped,
        Err(super::proc::ProcError::Spawn(e)) => {
            return Err(PrimeCortexError::Tool(format!("failed to spawn git: {e}")));
        }
        Err(super::proc::ProcError::Wait(e)) => {
            return Err(PrimeCortexError::Tool(format!("git failed: {e}")));
        }
    };
    if capped.timed_out {
        return Err(PrimeCortexError::Tool(format!(
            "git {:?} timed out after {}s",
            args.first().map(String::as_str).unwrap_or(""),
            GIT_TIMEOUT.as_secs()
        )));
    }
    Ok((
        capped.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&capped.stdout).into_owned(),
        String::from_utf8_lossy(&capped.stderr).into_owned(),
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
            mutates: false,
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
            // FIXED (T50): `line.split_at(2)` split inside a multi-byte
            // first char of a porcelain path (`ä…`); take the first two
            // *chars* as the status, the rest as the path.
            let mut char_iter = line.char_indices();
            let status_end = char_iter.nth(2).map_or(line.len(), |(b, _)| b);
            // SAFETY-UTF8: `status_end` comes from `char_indices`.
            #[allow(clippy::string_slice)]
            let (status, path) = (&line[..status_end], &line[status_end..]);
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
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let reference = checked_arg(optional_string(&arguments, "ref")?, "ref")?;
        let cached = arguments
            .get("cached")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let path_arg = checked_arg(optional_string(&arguments, "path")?, "path")?;

        let (stdout, _rel) = run_git_diff_for_path(
            &ctx.cwd,
            GitDiffCore {
                path: path_arg.as_deref(),
                staged: cached,
                reference: reference.as_deref(),
            },
        )
        .await?;
        let (diff, truncated) = truncate_middle(&stdout, MAX_TEXT_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "diff": diff,
            "truncated": truncated,
        })))
    }
}

/// Parameters for [`run_git_diff_for_path`] (shared by `git.diff` and
/// the `diff.view` review tool so both keep identical argv safety).
pub(crate) struct GitDiffCore<'a> {
    /// Workspace-relative pathspec (`None` = whole tree).
    pub path: Option<&'a str>,
    /// Diff the index (`--cached`) instead of the working tree.
    pub staged: bool,
    /// Revision to diff against.
    pub reference: Option<&'a str>,
}

/// Run `git diff` (argv-only, pathspec confined, leading-dash refs
/// rejected by callers). Returns `(diff_text, display_path)` where
/// `display_path` is the workspace-relative path or `"."` for the
/// whole tree.
pub(crate) async fn run_git_diff_for_path(
    cwd: &str,
    core: GitDiffCore<'_>,
) -> Result<(String, String)> {
    let (root, base) = workspace(cwd)?;
    let mut args: Vec<String> = vec!["diff".into()];
    if core.staged {
        args.push("--cached".into());
    }
    if let Some(r) = core.reference {
        args.push(r.to_owned());
    }
    let mut display = ".".to_owned();
    if let Some(p) = core.path {
        let confined = resolve_confined(cwd, p)?;
        let rel = confined.strip_prefix(&base).map_err(|_| {
            PrimeCortexError::PermissionDenied(format!("path escapes workspace: {p}"))
        })?;
        display = super::path::slash_path(rel);
        args.push("--".into());
        args.push(display.clone());
    }
    let (code, stdout, stderr) = run_git(&root, &args).await?;
    if code != 0 {
        return Err(PrimeCortexError::Tool(format!(
            "git diff failed (exit {code}): {}",
            stderr.trim()
        )));
    }
    Ok((stdout, display))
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
            mutates: false,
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

/// `git.commit` — commit staged changes (approval-gated, argv-only).
///
/// Safety contract:
/// - `requires_approval = true`: the agent loop asks the host/user
///   before anything is committed (deny-by-default when no approver
///   is attached).
/// - No shell, no push: only `git add` (confined pathspecs or explicit
///   `-a`) and `git commit` are spawned, each argument a single argv
///   entry. There is deliberately no push/fetch/remote operation.
/// - Paths: either an explicit `paths` list (every entry confined to
///   the workspace, leading-`-` rejected, then `git add -- <paths>`)
///   or `all = true` which adds the documented `-a` flag. With neither
///   (and no `paths`), only what is already staged is committed.
/// - `message` is required and passed as one `-m` argv entry (never a
///   shell string). Empty/whitespace-only messages are rejected.
/// - Branch check: optional `expected_branch` must equal the current
///   branch (`git rev-parse --abbrev-ref HEAD`); a detached HEAD or a
///   mismatch aborts before staging/committing. The branch actually
///   committed on is always reported in the result.
pub struct GitCommitTool;

#[async_trait]
impl Tool for GitCommitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.commit".to_owned(),
            description: "Commit changes in the workspace repository (approval-gated; \
                 never pushes). Pass a commit `message` (required). Optionally commit \
                 only the listed workspace-relative `paths` (staged first), or set \
                 `all: true` to stage every tracked change. Optionally require the \
                 current branch to equal `expected_branch`."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "message": {"type": "string", "description": "Commit message (required, non-empty)."},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Workspace-relative paths to stage before committing. Mutually exclusive with `all`."},
                    "all": {"type": "boolean", "description": "Stage all tracked changes (`git commit -a`) instead of only staged/listed paths. Default false."},
                    "expected_branch": {"type": "string", "description": "Abort unless the current branch equals this name."}
                },
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let message = required_string(&arguments, "message")?;
        if message.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "argument `message` must not be empty".to_owned(),
            ));
        }
        let paths = string_array(&arguments, "paths")?;
        let all = optional_bool(&arguments, "all", false)?;
        if all && !paths.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "arguments `paths` and `all` are mutually exclusive".to_owned(),
            ));
        }
        let expected_branch = checked_arg(
            optional_string(&arguments, "expected_branch")?,
            "expected_branch",
        )?;

        let (root, base) = workspace(&ctx.cwd)?;

        // Branch check first: never stage/commit on the wrong branch,
        // and never on a detached HEAD (there is no branch to report).
        let (code, stdout, stderr) = run_git(
            &root,
            &["rev-parse".into(), "--abbrev-ref".into(), "HEAD".into()],
        )
        .await?;
        if code != 0 {
            return Err(PrimeCortexError::Tool(format!(
                "git.commit branch check failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let branch = stdout.trim().to_owned();
        if branch.is_empty() || branch == "HEAD" {
            return Err(PrimeCortexError::PermissionDenied(
                "git.commit refused on a detached HEAD (no branch)".to_owned(),
            ));
        }
        if let Some(expected) = &expected_branch
            && branch != *expected
        {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "git.commit refused: branch check failed (expected {expected:?}, on {branch:?})"
            )));
        }

        // Stage explicit paths (confined, argv-only, `--` separator so a
        // pathspec can never be read as an option even after checks).
        let mut staged_paths: Vec<String> = Vec::new();
        if !paths.is_empty() {
            for p in &paths {
                let confined = resolve_confined(&ctx.cwd, p)?;
                let rel = confined
                    .strip_prefix(&base)
                    .map_err(|_| {
                        PrimeCortexError::PermissionDenied(format!("path escapes workspace: {p}"))
                    })?
                    .to_path_buf();
                staged_paths.push(super::path::slash_path(&rel));
            }
            let mut add_args: Vec<String> = vec!["add".into(), "--".into()];
            add_args.extend(staged_paths.iter().cloned());
            let (code, _stdout, stderr) = run_git(&root, &add_args).await?;
            if code != 0 {
                return Err(PrimeCortexError::Tool(format!(
                    "git.commit staging failed (exit {code}): {}",
                    stderr.trim()
                )));
            }
        }

        let mut commit_args: Vec<String> = vec!["commit".into()];
        if all {
            commit_args.push("-a".into());
        }
        commit_args.push("-m".into());
        commit_args.push(message.clone());
        if !paths.is_empty() {
            commit_args.push("--".into());
            commit_args.extend(staged_paths.iter().cloned());
        }
        let (code, stdout, stderr) = run_git(&root, &commit_args).await?;
        if code != 0 {
            return Err(PrimeCortexError::Tool(format!(
                "git.commit failed (exit {code}): {}",
                stderr.trim()
            )));
        }

        // Report the new HEAD sha so callers never have to re-query.
        let sha = match run_git(&root, &["rev-parse".into(), "HEAD".into()]).await {
            Ok((0, out, _)) => out.trim().to_owned(),
            _ => String::new(),
        };
        Ok(ToolOutput::ok(serde_json::json!({
            "committed": true,
            "branch": branch,
            "sha": sha,
            "message": message,
            "paths": staged_paths,
            "all": all,
            "output": truncate_middle(stdout.trim(), MAX_TEXT_CHARS).0,
        })))
    }
}

/// Optional string-array argument (present but wrong-typed is an error;
/// every entry must be a non-empty string not starting with `-`).
fn string_array(arguments: &serde_json::Value, name: &str) -> Result<Vec<String>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "argument `{name}` must be an array of strings"
                    )));
                };
                if text.trim().is_empty() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "argument `{name}` must not contain empty entries"
                    )));
                }
                if text.starts_with('-') {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "argument `{name}` entry must not start with '-': {text:?}"
                    )));
                }
                out.push(text.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(PrimeCortexError::InvalidInput(format!(
            "argument `{name}` must be an array of strings"
        ))),
    }
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
