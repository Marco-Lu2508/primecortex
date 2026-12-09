//! `fs.*` tools, confined to the session working directory.

use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};

/// Resolve `path` relative to `cwd`, rejecting escapes (`..`, absolute-outside).
///
/// Targets that do not exist yet (write-new-file) cannot be canonicalized, so
/// we canonicalize the nearest existing ancestor and lexically resolve the
/// remaining components (`.`/`..`) against it before the prefix check.
fn confined(cwd: &str, path: &str) -> Result<PathBuf> {
    let base = PathBuf::from(cwd);
    let joined = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        base.join(path)
    };
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.clone());
    let target = canonicalize_nearest_existing(&joined);
    if target.starts_with(&base_canon) {
        Ok(target)
    } else {
        Err(PrimeCortexError::PermissionDenied(format!(
            "path escapes workspace: {path}"
        )))
    }
}

/// Canonicalize the nearest existing ancestor of `path`, then resolve the
/// remaining (non-existing) tail components lexically.
fn canonicalize_nearest_existing(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let mut ancestor = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !ancestor.as_os_str().is_empty() {
        if ancestor.exists() {
            let mut resolved = ancestor.canonicalize().unwrap_or(ancestor);
            for part in tail.iter().rev() {
                let part = Path::new(part);
                for comp in part.components() {
                    match comp {
                        std::path::Component::CurDir => {}
                        std::path::Component::ParentDir => {
                            resolved.pop();
                        }
                        std::path::Component::Normal(name) => resolved.push(name),
                        _ => {}
                    }
                }
            }
            return resolved;
        }
        match (
            ancestor.parent().map(Path::to_path_buf),
            ancestor.file_name().map(|n| n.to_owned()),
        ) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                ancestor = parent;
            }
            _ => break,
        }
    }
    path.to_path_buf()
}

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
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("fs.read requires string `path`".to_owned())
            })?;
        let full = confined(&ctx.cwd, path)?;
        let text = tokio::fs::read_to_string(&full)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("fs.read {path}: {e}")))?;
        Ok(ToolOutput::ok(
            serde_json::json!({"path": path, "content": text}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confined_rejects_parent_escape() {
        let dir = std::env::temp_dir();
        let err =
            confined(dir.to_str().expect("utf8"), "../outside.txt").expect_err("escape must fail");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    }

    #[test]
    fn confined_allows_inside_new_file() {
        let dir = std::env::temp_dir();
        let ok = confined(
            dir.to_str().expect("utf8"),
            "primecortex-new-subdir/new-file.txt",
        )
        .expect("inside path must be allowed");
        assert!(ok.ends_with("primecortex-new-subdir/new-file.txt"));
    }

    #[test]
    fn confined_allows_dotdot_that_stays_inside() {
        let dir = std::env::temp_dir();
        let ok = confined(dir.to_str().expect("utf8"), "a/../b.txt").expect("stays inside");
        assert!(ok.ends_with("b.txt"));
    }
}
