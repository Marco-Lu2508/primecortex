//! `fs.*` tools, confined to the session working directory.

use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Component, Path, PathBuf};

/// Resolve `path` relative to `cwd`, rejecting escapes (`..`, absolute-outside).
fn confined(cwd: &str, path: &str) -> Result<PathBuf> {
    let base = PathBuf::from(cwd);
    let joined = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        base.join(path)
    };
    let base_canon = base.canonicalize().unwrap_or_else(|_| normalize(&base));
    let target_canon = joined.canonicalize().unwrap_or_else(|_| normalize(&joined));
    if target_canon.starts_with(&base_canon) {
        Ok(target_canon)
    } else {
        Err(PrimeCortexError::PermissionDenied(format!(
            "path escapes workspace: {path}"
        )))
    }
}

/// Lexically resolve `.`/`..` without touching the filesystem, so a
/// not-yet-existing target cannot smuggle `base/../outside` past the
/// prefix check.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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
}
