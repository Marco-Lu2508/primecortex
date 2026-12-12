//! `lsp.diagnostics` — fast workspace compiler/LSP diagnostics (read-only).
//!
//! Runs either:
//! 1. An operator-configured command template (`PRIMECORTEX_LSP_CMD`, argv-only
//!    split on whitespace with optional `{path}` placeholder) when set, OR
//! 2. `cargo check --message-format=json` (plus optional `-p <package>`) when
//!    the workspace contains a `Cargo.toml` and `cargo` is available.
//!
//! Output flows through [`super::shape_stream_output`], so compiler errors are
//! deduplicated, ordered cleanly, and bounded before reaching the model.
//! Without a configured backend or Cargo manifest, returns an honest
//! `Unsupported`.

use super::path::{optional_string, optional_usize, resolve_confined};
use super::{scrubbed_env, shape_stream_output};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::process::Stdio;
use std::time::Duration;

/// Env var for an operator-configured diagnostics/LSP runner command.
pub const LSP_CMD_ENV: &str = "PRIMECORTEX_LSP_CMD";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 300;

/// `lsp.diagnostics` — fast read-only compiler/LSP diagnostics for the workspace.
pub struct LspDiagnosticsTool;

#[async_trait]
impl Tool for LspDiagnosticsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp.diagnostics".to_owned(),
            description: "Run fast read-only compiler/LSP diagnostics in the workspace without \
                 executing tests. Uses PRIMECORTEX_LSP_CMD when configured, or `cargo check \
                 --message-format=json` in Cargo workspaces (with optional `package` filter). \
                 Returns shaped, deduplicated diagnostics and exit_code."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional workspace-relative path or subdir (default: workspace root)."},
                    "package": {"type": "string", "description": "Optional Cargo package (-p <package>) for faster targeted checks."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 60, max 300)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = optional_string(&arguments, "path")?;
        let package = optional_string(&arguments, "package")?;
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

        let workdir = match &path_arg {
            Some(p) => {
                let resolved = resolve_confined(&ctx.cwd, p)?;
                if resolved.is_file() {
                    resolved
                        .parent()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_else(|| std::path::PathBuf::from(&ctx.cwd))
                } else {
                    resolved
                }
            }
            None => resolve_confined(&ctx.cwd, ".")?,
        };

        let (program, args, backend_label): (String, Vec<String>, &'static str) = if let Ok(raw) =
            std::env::var(LSP_CMD_ENV)
            && !raw.trim().is_empty()
        {
            let mut parts: Vec<String> = raw
                .split_whitespace()
                .map(|tok| tok.replace("{path}", path_arg.as_deref().unwrap_or(".")))
                .collect();
            let prog = parts.remove(0);
            (prog, parts, "configured_lsp_cmd")
        } else if std::path::Path::new(&ctx.cwd).join("Cargo.toml").exists()
            || workdir.join("Cargo.toml").exists()
        {
            let mut args = vec![
                "check".to_owned(),
                "--message-format=json".to_owned(),
                "--all-targets".to_owned(),
            ];
            if let Some(pkg) = package.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if pkg.starts_with('-') {
                    return Err(PrimeCortexError::InvalidInput(
                        "lsp.diagnostics `package` must not start with `-`".to_owned(),
                    ));
                }
                args.push("-p".to_owned());
                args.push(pkg.to_owned());
            }
            ("cargo".to_owned(), args, "cargo_check")
        } else {
            return Err(PrimeCortexError::Unsupported(format!(
                "lsp.diagnostics: no Cargo.toml found in workspace and {LSP_CMD_ENV} is not set"
            )));
        };

        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&args)
            .current_dir(&workdir)
            .env_clear()
            .envs(scrubbed_env())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::Unsupported(format!(
                    "lsp.diagnostics: executable `{program}` not found on PATH"
                ))
            } else {
                PrimeCortexError::Tool(format!("lsp.diagnostics spawn `{program}`: {e}"))
            }
        })?;

        let output =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
                .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => {
                    return Err(PrimeCortexError::Tool(format!(
                        "lsp.diagnostics wait `{program}`: {e}"
                    )));
                }
                Err(_) => {
                    return Ok(ToolOutput::ok(serde_json::json!({
                        "backend": backend_label,
                        "timed_out": true,
                        "exit_code": serde_json::Value::Null,
                        "diagnostics": format!("diagnostics timed out after {timeout_secs}s"),
                    })));
                }
            };

        let exit_code = output.status.code();
        let stdout_raw = String::from_utf8_lossy(&output.stdout);
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let (shaped_stdout, stdout_cut) = shape_stream_output(&stdout_raw);
        let (shaped_stderr, stderr_cut) = shape_stream_output(&stderr_raw);

        Ok(ToolOutput::ok(serde_json::json!({
            "backend": backend_label,
            "timed_out": false,
            "exit_code": exit_code,
            "ok": exit_code == Some(0),
            "diagnostics": shaped_stdout,
            "stderr": shaped_stderr,
            "truncated": stdout_cut || stderr_cut,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn temp_cwd(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-lsp-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.canonicalize().expect("canonical temp dir")
    }

    #[tokio::test]
    async fn reports_unsupported_without_cargo_or_env() {
        let dir = temp_cwd("unsupported");
        let tool = LspDiagnosticsTool;
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s1".to_owned(),
        };
        let err = tool
            .run(&ctx, serde_json::json!({}))
            .await
            .expect_err("must be unsupported");
        assert!(matches!(err, PrimeCortexError::Unsupported(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_flag_like_package_name() {
        let dir = temp_cwd("badpkg");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.1.0\"\n",
        )
        .expect("manifest");
        let tool = LspDiagnosticsTool;
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s1".to_owned(),
        };
        let err = tool
            .run(&ctx, serde_json::json!({"package": "--version"}))
            .await
            .expect_err("flag rejected");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
