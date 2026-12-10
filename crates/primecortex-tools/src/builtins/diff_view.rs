//! `diff.view` — read-only per-file diff review tool.
//!
//! Thin, review-shaped wrapper over the same argv-only `git diff`
//! plumbing as `git.diff`, but scoped to exactly one workspace file
//! (or the whole tree) with structured metadata (path, staged/working
//! tree, additions/deletions grepped from the `---`/`+++` hunks) so
//! review flows get a stable envelope instead of re-parsing raw diff
//! text. Read-only: spawns `git diff` only, never stages or commits.

use super::git::{GitDiffCore, run_git_diff_for_path};
use super::path::{optional_bool, optional_string, truncate_middle};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};

/// Output cap (characters) for the diff text.
const MAX_TEXT_CHARS: usize = 30_000;

/// `diff.view` — unified diff for one file (read-only).
pub struct DiffViewTool;

#[async_trait]
impl Tool for DiffViewTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "diff.view".to_owned(),
            description: "Show the unified diff for one workspace file (read-only review view). \
                 Pass `path` for a single file, or omit it for the whole tree. `staged: true` \
                 diffs the index; `ref` diffs against a revision."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file to diff (omit for the whole tree)."},
                    "staged": {"type": "boolean", "description": "Diff the index instead of the working tree (default: false)."},
                    "ref": {"type": "string", "description": "Revision to diff against (e.g. HEAD)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = optional_string(&arguments, "path")?;
        let staged = optional_bool(&arguments, "staged", false)?;
        let reference = optional_string(&arguments, "ref")?;
        if let Some(r) = &reference
            && r.starts_with('-')
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "argument `ref` must not start with '-': {r:?}"
            )));
        }
        let (diff, rel_path) = run_git_diff_for_path(
            &ctx.cwd,
            GitDiffCore {
                path: path_arg.as_deref(),
                staged,
                reference: reference.as_deref(),
            },
        )
        .await?;
        let (text, truncated) = truncate_middle(&diff, MAX_TEXT_CHARS);
        let additions = text
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .count();
        let deletions = text
            .lines()
            .filter(|l| l.starts_with('-') && !l.starts_with("---"))
            .count();
        Ok(ToolOutput::ok(serde_json::json!({
            "path": rel_path,
            "staged": staged,
            "ref": reference,
            "additions": additions,
            "deletions": deletions,
            "diff": text,
            "truncated": truncated,
        })))
    }
}
