//! `computer.screenshot` / `computer.click` / `computer.type` —
//! honest computer-use hooks. Nothing here fakes GUI automation:
//!
//! - `computer.screenshot` runs only when
//!   `PRIMECORTEX_SCREENSHOT_CMD` names an existing local tool
//!   (command template, shell-free argv; `{output}` placeholder or
//!   appended). The tool writes a PNG into the workspace cwd; the
//!   output is verified by magic bytes. Without the env var the
//!   tool honestly returns `Unsupported` naming it.
//! - `computer.click` / `computer.type` are **always** honest
//!   `Unsupported` in this build: PrimeCortex ships no GUI
//!   automation backend, and pretending to click/type would be a
//!   lie. They exist as named hooks so callers get a truthful
//!   answer instead of "unknown tool".

use super::image::detect_image;
use super::path::{
    optional_string, optional_usize, relative_display, required_string, resolve_confined,
    truncate_middle,
};
use super::scrubbed_env;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Env var naming the local screenshot command template.
pub(crate) const SCREENSHOT_CMD_ENV: &str = "PRIMECORTEX_SCREENSHOT_CMD";
/// Default screenshot timeout (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the screenshot timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 120;
/// Output cap per stream (characters), same order as `shell.run`.
const MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on the produced screenshot (bytes, 32 MiB).
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Cap on typed text (characters).
const MAX_TYPE_CHARS: usize = 10_000;

/// Nonempty env value (trimmed-empty counts as unset).
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Configured screenshot command template, honestly `Unsupported`
/// when unset or pointing at a missing binary.
pub(crate) fn configured_screenshot_cmd() -> Result<String> {
    let template = env_nonempty(SCREENSHOT_CMD_ENV).ok_or_else(|| {
        PrimeCortexError::Unsupported(format!(
            "computer.screenshot is not configured: {SCREENSHOT_CMD_ENV} is unset — set it to \
             a locally installed screenshot tool command template (e.g. \
             \"my-shot --out {{output}}\") that writes a PNG into the workspace. Without it \
             computer.screenshot stays disabled; PrimeCortex fakes no GUI automation."
        ))
    })?;
    let first = template
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    if first.is_empty() || !Path::new(&first).is_file() {
        return Err(PrimeCortexError::Unsupported(format!(
            "computer.screenshot: {SCREENSHOT_CMD_ENV} binary {first:?} does not exist; point \
             it at an installed screenshot CLI or computer.screenshot stays disabled"
        )));
    }
    Ok(template)
}

/// Build the screenshot argv (pure; unit-tested):
/// whitespace-split template, `{output}` substituted (appended when
/// no placeholder exists).
pub(crate) fn build_screenshot_command(template: &str, output: &str) -> Vec<String> {
    let mut argv: Vec<String> = template
        .split_whitespace()
        .map(|tok| tok.replace("{output}", output))
        .collect();
    if !template.contains("{output}") {
        argv.push(output.to_owned());
    }
    argv
}

/// `computer.screenshot` — capture a PNG through the configured
/// local tool (approval-gated: it spawns an operator binary and
/// captures the screen).
pub struct ComputerScreenshotTool;

#[async_trait]
impl Tool for ComputerScreenshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.screenshot".to_owned(),
            description: "Capture a PNG screenshot through the operator-configured local tool \
                 named by PRIMECORTEX_SCREENSHOT_CMD (shell-free argv template with an \
                 {output} placeholder, or the output path appended). Requires approval. \
                 Without a configured tool this honestly returns Unsupported and captures \
                 nothing — PrimeCortex fakes no GUI automation. Output is verified by \
                 magic bytes and capped at 32 MiB."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "output_path": {"type": "string", "description": "PNG output path inside the workspace (default: screenshot.png)."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 30, max 120)."}
                },
                "required": [],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let output_arg = optional_string(&arguments, "output_path")?
            .unwrap_or_else(|| "screenshot.png".to_owned());
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

        // Fail closed before touching the filesystem or any process.
        let template = configured_screenshot_cmd()?;

        let out_path = resolve_confined(&ctx.cwd, &output_arg)?;
        if let Some(parent) = out_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                PrimeCortexError::Tool(format!("computer.screenshot: create output dir: {e}"))
            })?;
        }
        let _ = tokio::fs::remove_file(&out_path).await;

        let output_str = out_path.to_string_lossy().into_owned();
        let argv = build_screenshot_command(&template, &output_str);
        let Some((bin, args)) = argv.split_first() else {
            return Err(PrimeCortexError::Unsupported(
                "computer.screenshot: configured command template is empty".to_owned(),
            ));
        };
        let mut command = tokio::process::Command::new(bin);
        command
            .args(args)
            .current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();
        for (key, value) in scrubbed_env() {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY (process-group): `pre_exec` only calls `setpgid`,
            // which is async-signal-safe; no Rust object state is touched.
            unsafe {
                command.as_std_mut().pre_exec(|| {
                    if libc_setpgid() != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = command.spawn().map_err(|e| {
            PrimeCortexError::Tool(format!("computer.screenshot: cannot run {bin:?}: {e}"))
        })?;
        let pid = child.id().map(|v| v as i32);
        let output = match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(PrimeCortexError::Tool(format!(
                    "computer.screenshot: backend failed: {e}"
                )));
            }
            Err(_) => {
                kill_process_tree(pid.unwrap_or(-1));
                let _ = tokio::fs::remove_file(&out_path).await;
                return Ok(ToolOutput::ok(serde_json::json!({
                    "timed_out": true,
                    "bytes": 0,
                    "stdout": "",
                    "stderr": format!("screenshot timed out after {timeout_secs}s and was killed"),
                    "truncated": false,
                })));
            }
        };
        let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
        let (stdout, stdout_cut) = truncate_middle(&stdout_text, MAX_OUTPUT_CHARS);
        let (stderr, stderr_cut) = truncate_middle(&stderr_text, MAX_OUTPUT_CHARS);
        if !output.status.success() {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "computer.screenshot: backend exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let meta = tokio::fs::metadata(&out_path).await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "computer.screenshot: backend exited 0 but wrote no image at {}: {e}",
                out_path.display()
            ))
        })?;
        if meta.len() > MAX_IMAGE_BYTES {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "computer.screenshot: image is {} bytes, over the {MAX_IMAGE_BYTES}-byte cap; removed",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&out_path).await.unwrap_or_default();
        let Some(info) = detect_image(&bytes) else {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(
                "computer.screenshot: backend output is not a recognized image \
                 (magic bytes match no PNG/JPEG/GIF/WebP/BMP signature); removed"
                    .to_owned(),
            ));
        };
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "output_path": relative_display(&base, &out_path),
            "format": info.format,
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "bytes": bytes.len(),
            "timed_out": false,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": stdout_cut || stderr_cut,
        })))
    }
}

/// Shared honest message for the click/type hooks.
fn no_gui_automation(tool: &str) -> PrimeCortexError {
    PrimeCortexError::Unsupported(format!(
        "{tool} has no GUI-automation backend in this build: PrimeCortex ships no \
         mouse/keyboard automation and fakes none. Use computer.screenshot (with \
         PRIMECORTEX_SCREENSHOT_CMD configured) for capture, or drive the real GUI \
         yourself — {tool} will not pretend to click/type."
    ))
}

/// `computer.click` — honest hook: always `Unsupported` here.
pub struct ComputerClickTool;

#[async_trait]
impl Tool for ComputerClickTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.click".to_owned(),
            description: "Click at (x, y) — honest hook: this build ships no GUI-automation \
                 backend, so this always returns Unsupported. It never fakes a click."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x": {"type": "integer", "description": "Horizontal pixel coordinate."},
                    "y": {"type": "integer", "description": "Vertical pixel coordinate."}
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let _x = required_string(&arguments, "x").or_else(|_| {
            arguments
                .get("x")
                .and_then(serde_json::Value::as_i64)
                .map(|v| v.to_string())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("requires integer argument `x`".to_owned())
                })
        })?;
        let _y = required_string(&arguments, "y").or_else(|_| {
            arguments
                .get("y")
                .and_then(serde_json::Value::as_i64)
                .map(|v| v.to_string())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("requires integer argument `y`".to_owned())
                })
        })?;
        Err(no_gui_automation("computer.click"))
    }
}

/// `computer.type` — honest hook: always `Unsupported` here.
pub struct ComputerTypeTool;

#[async_trait]
impl Tool for ComputerTypeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.type".to_owned(),
            description: "Type text into the focused window — honest hook: this build ships \
                 no GUI-automation backend, so this always returns Unsupported. It never \
                 fakes typing."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Text that would be typed."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "text")?;
        if text.chars().count() > MAX_TYPE_CHARS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "computer.type `text` exceeds the {MAX_TYPE_CHARS}-character cap"
            )));
        }
        Err(no_gui_automation("computer.type"))
    }
}

#[cfg(unix)]
fn libc_setpgid() -> i32 {
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    // SAFETY: plain FFI call with constant args; no Rust state touched.
    unsafe { setpgid(0, 0) }
}

#[cfg(unix)]
fn kill_process_tree(pid: i32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: FFI kill with constant signal numbers; ESRCH tolerated.
    unsafe {
        let _ = kill(-pid, 9);
        let _ = kill(pid, 9);
    }
}

#[cfg(not(unix))]
fn kill_process_tree(pid: i32) {
    let _ = pid;
}

#[cfg(test)]
#[path = "computer_tests.rs"]
mod tests;
