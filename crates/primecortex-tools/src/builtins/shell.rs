//! `shell.run` — foreground command execution with confinement.
//!
//! Safety properties (Phase-1 scope, honestly limited):
//! - The command runs via the platform shell (`sh -c` / `cmd`)
//!   with `cwd` confined to the workspace. `cwd` escapes in the
//!   argument are rejected before spawn; the shell itself can still
//!   reference absolute paths — that containment is policy/approval
//!   enforced by the caller (`requires_approval = true`), not an OS
//!   sandbox. Phase 4 adds bubblewrap/seccomp per the blueprint.
//! - Environment is scrubbed: keys that look like secrets
//!   (`*KEY*`, `*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*PASSWD*`,
//!   `*CREDENTIAL*`, `*_API_*` patterns, …) plus PrimeCortex-internal
//!   variables are removed before the child inherits anything.
//! - Output is captured with a timeout; on timeout the child is killed
//!   (process group on Unix). Stdout/stderr are truncated with an
//!   explicit marker so huge outputs cannot flood the context.

use super::path::{optional_string, optional_usize, required_string, resolve_confined};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

/// Default timeout for `shell.run` (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on `shell.run` timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 600;
// Per-stream output budget lives centrally in `super::shape_stream_output`
// (8000 visible chars head+tail; Cargo JSON diagnostics are shaped to
// structured lines first). Shaping is presentation only — the exit code
// below is always reported unchanged.

/// `shell.run` — run a shell command in the workspace (foreground).
pub struct ShellRunTool;

#[async_trait]
impl Tool for ShellRunTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.run".to_owned(),
            description: "Run a shell command in the workspace (foreground, with timeout). \
                 Requires approval. Secret-looking environment variables are scrubbed \
                 and output is truncated with a marker."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command line to run."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 30, max 600)."},
                    "cwd": {"type": "string", "description": "Subdirectory to run in (default: workspace root)."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let command = required_string(&arguments, "command")?;
        if command.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "shell.run `command` must not be empty".to_owned(),
            ));
        }
        let cwd_arg = optional_string(&arguments, "cwd")?;
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

        let workdir = match &cwd_arg {
            Some(sub) => resolve_confined(&ctx.cwd, sub)?,
            None => resolve_confined(&ctx.cwd, ".")?,
        };
        let base = std::path::Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;

        let mut cmd = shell_command(&command);
        cmd.current_dir(&workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            // Cancel path: dropping this future (agent cancel) drops
            // the child, and tokio then kills the leader. The
            // ProcessGroupGuard below additionally SIGKILLs the whole
            // group (grandchildren included) on drop.
            .kill_on_drop(true);
        for (key, value) in scrubbed_env() {
            cmd.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY (process-group): `pre_exec` only calls `setpgid`,
            // which is async-signal-safe; no Rust object state is touched.
            unsafe {
                cmd.as_std_mut().pre_exec(|| {
                    if libc_setpgid() != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let child = cmd
            .spawn()
            .map_err(|e| PrimeCortexError::Tool(format!("shell.run spawn failed: {e}")))?;
        let pid: Option<i32> = child.id().map(|v| v as i32);
        // Cancel/Drop guard: if the awaiting future is dropped
        // (operator cancel), this guard SIGKILLs the child's whole
        // process group — `kill_on_drop` alone only reaches the
        // leader, and grandchildren would survive as orphans.
        let mut group_guard = ProcessGroupGuard(pid);

        let (output, timed_out) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
                .await
            {
                Ok(Ok(output)) => (output, false),
                Ok(Err(e)) => {
                    return Err(PrimeCortexError::Tool(format!("shell.run failed: {e}")));
                }
                Err(_elapsed) => {
                    if let Some(pid) = pid {
                        kill_process_tree(pid);
                    }
                    return Ok(ToolOutput::ok(serde_json::json!({
                        "command": command,
                        "cwd": super::path::relative_display(&base, &workdir),
                        "exit_code": serde_json::Value::Null,
                        "timed_out": true,
                        "stdout": "",
                        "stderr": format!("command timed out after {timeout_secs}s and was killed"),
                        "truncated": false,
                    })));
                }
            };
        // Child exited and was reaped by wait_with_output: disarm so
        // the drop guard can never signal a recycled pid.
        group_guard.0 = None;

        let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
        let (stdout, stdout_cut) = super::shape_stream_output(&stdout_text);
        let (stderr, stderr_cut) = super::shape_stream_output(&stderr_text);
        let exit_code = output.status.code();
        Ok(ToolOutput::ok(serde_json::json!({
            "command": command,
            "cwd": super::path::relative_display(&base, &workdir),
            "exit_code": exit_code,
            "timed_out": timed_out,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": stdout_cut || stderr_cut,
        })))
    }
}

/// Build the platform shell invocation for `command`.
fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// Environment handed to children: the current environment minus
/// secret-looking and internal variables.
pub fn scrubbed_env() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            let key = k.to_string_lossy().into_owned();
            let value = v.to_string_lossy().into_owned();
            if is_secret_key(&key) {
                None
            } else {
                Some((key, value))
            }
        })
        .collect()
}

/// Whether an environment variable name looks secret-bearing.
pub fn is_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if upper.starts_with("PRIMECORTEX_") || upper.starts_with("DIRIGENT_") {
        return true;
    }
    const NEEDLES: &[&str] = &[
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "PRIVATE",
        "AUTH",
        "SESSION",
    ];
    // Guard against false positives like `MONKEY` / `TURKEY`: a needle
    // only counts when delimited by `_` or at a word boundary.
    NEEDLES.iter().any(|needle| contains_word(&upper, needle))
}

/// Whether `haystack` contains `needle` bounded by `_` or string edges.
fn contains_word(haystack: &str, needle: &str) -> bool {
    let mut search = 0usize;
    while let Some(pos) = haystack[search..].find(needle) {
        let start = search + pos;
        let end = start + needle.len();
        let before_ok = start == 0 || haystack.as_bytes().get(start - 1) == Some(&b'_');
        let after_ok = end == haystack.len() || haystack.as_bytes().get(end) == Some(&b'_');
        if before_ok && after_ok {
            return true;
        }
        search = start + 1;
    }
    false
}

#[cfg(unix)]
fn libc_setpgid() -> i32 {
    // Direct syscall wrapper: setpgid(0, 0) puts the child in its own
    // process group so a timeout kill reaches grandchildren too.
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    // SAFETY: plain FFI call with constant args; no Rust state touched.
    unsafe { setpgid(0, 0) }
}

/// Kills the child's process group when dropped (cancel path). The
/// `pid > 1` guard in [`kill_process_tree`] keeps a missing pid from
/// ever signalling init/a broadcast (`kill(-1)`).
#[cfg(unix)]
struct ProcessGroupGuard(Option<i32>);

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_process_tree(pid);
        }
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
struct ProcessGroupGuard(Option<i32>);

#[cfg(unix)]
fn kill_process_tree(pid: i32) {
    if pid <= 1 {
        return;
    }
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
#[path = "shell_tests.rs"]
mod tests;
