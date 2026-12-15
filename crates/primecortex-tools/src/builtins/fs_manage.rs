//! `fs.delete` / `fs.move` — workspace-confined removal and rename.
//!
//! Both tools resolve every path through the shared confinement
//! resolver (symlink escapes via canonicalized ancestors are
//! rejected), additionally refuse the workspace root itself and any
//! path with a `.git` component, and mutate only inside the
//! workspace. They carry the same approval class as `fs.write`
//! (`mutates: true`, `requires_approval: false`); the agent loop
//! snapshots their affected paths before dispatch (see
//! `primecortex_core::checkpoint::affected_paths`), so `/undo`
//! restores a deletion or a move.

use super::path::{
    optional_bool, relative_display, required_string, resolve_confined, workspace_root,
};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};

/// Resolve `arg` inside `cwd` and apply the delete/move refusals:
/// the workspace root itself and any `.git` component are refused
/// in addition to the resolver's escape checks. Returns the
/// resolved absolute path and the canonical workspace root.
fn confined_target(cwd: &str, arg: &str) -> Result<(PathBuf, PathBuf)> {
    let full = resolve_confined(cwd, arg)?;
    let base = workspace_root(cwd)?;
    if full == base {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "refusing to act on the workspace root itself: {arg}"
        )));
    }
    let rel = full.strip_prefix(&base).unwrap_or(&full);
    // Case-insensitive: on case-insensitive filesystems `.GIT`
    // names the same directory as `.git` (F1 optional hardening).
    if rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".git"))
    }) {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "refusing path inside .git: {arg}"
        )));
    }
    Ok((full, base))
}

/// First string argument among `names` (alias-tolerant move args).
fn first_string(arguments: &serde_json::Value, names: &[&str]) -> Result<String> {
    for name in names {
        if let Some(v) = arguments.get(name).and_then(|v| v.as_str()) {
            return Ok(v.to_owned());
        }
    }
    Err(PrimeCortexError::InvalidInput(format!(
        "requires string argument `{}`",
        names[0]
    )))
}

/// Remove `path` (file/symlink via remove_file, tree via
/// remove_dir_all). Caller has established the entry exists.
async fn remove_entry(path: &Path) -> Result<()> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        tokio::fs::remove_dir_all(path).await
    } else {
        tokio::fs::remove_file(path).await
    }
    .map_err(PrimeCortexError::from)
}

/// `fs.delete` — delete a file, or a directory tree with
/// `recursive: true`, inside the workspace.
pub struct FsDeleteTool;

#[async_trait]
impl Tool for FsDeleteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.delete".to_owned(),
            description: "Delete a file inside the workspace, or a directory tree when \
                recursive is true. Refuses the workspace root, .git paths, and escapes \
                outside the workspace."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative path to delete."},
                    "recursive": {"type": "boolean", "description": "Allow deleting a non-empty directory tree (default false)."}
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
        let recursive = optional_bool(&arguments, "recursive", false)?;
        let (full, base) = confined_target(&ctx.cwd, &path_arg)?;
        let meta = tokio::fs::symlink_metadata(&full).await.map_err(|_| {
            PrimeCortexError::InvalidInput(format!("path does not exist: {path_arg}"))
        })?;
        let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
        if is_dir && !recursive {
            return Err(PrimeCortexError::InvalidInput(format!(
                "{path_arg} is a directory; pass recursive: true to delete it"
            )));
        }
        remove_entry(&full).await?;
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &full),
            "deleted": true,
            "kind": if is_dir { "dir" } else { "file" },
        })))
    }
}

/// `fs.move` — rename a file or directory within the workspace.
pub struct FsMoveTool;

#[async_trait]
impl Tool for FsMoveTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fs.move".to_owned(),
            description: "Rename or move a file or directory inside the workspace. Refuses \
                to overwrite an existing destination unless overwrite is true, and refuses \
                the workspace root, .git paths, and escapes outside the workspace."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "Workspace-relative source path."},
                    "to": {"type": "string", "description": "Workspace-relative destination path."},
                    "overwrite": {"type": "boolean", "description": "Replace an existing destination (default false)."}
                },
                "required": ["from", "to"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let from_arg = first_string(&arguments, &["from", "source", "path"])?;
        let to_arg = first_string(&arguments, &["to", "destination", "new_path", "target"])?;
        let overwrite = optional_bool(&arguments, "overwrite", false)?;
        let (src, base) = confined_target(&ctx.cwd, &from_arg)?;
        let (dst, _) = confined_target(&ctx.cwd, &to_arg)?;
        if tokio::fs::symlink_metadata(&src).await.is_err() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "source path does not exist: {from_arg}"
            )));
        }
        if src == dst {
            return Err(PrimeCortexError::InvalidInput(
                "source and destination are the same path".to_owned(),
            ));
        }
        if dst.starts_with(&src) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "cannot move {from_arg} into itself: {to_arg}"
            )));
        }
        let mut replaced = false;
        if tokio::fs::symlink_metadata(&dst).await.is_ok() {
            if !overwrite {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "destination already exists: {to_arg} (pass overwrite: true to replace it)"
                )));
            }
            remove_entry(&dst).await?;
            replaced = true;
        }
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(&src, &dst).await?;
        Ok(ToolOutput::ok(serde_json::json!({
            "from": relative_display(&base, &src),
            "to": relative_display(&base, &dst),
            "moved": true,
            "overwritten": replaced,
        })))
    }
}

#[cfg(test)]
#[path = "fs_manage_tests.rs"]
mod tests;
