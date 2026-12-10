//! `code.exec` — run code snippets inside a real OS sandbox when one is
//! configured, honest `Unsupported` otherwise.
//!
//! Safety contract (no fake execution, ever):
//! - The snippet runs only when `PRIMECORTEX_CODE_SANDBOX` names an
//!   existing sandbox launcher binary (e.g. a `bwrap` wrapper script
//!   the operator controls). Without one, the tool returns
//!   `Unsupported` *before* writing or spawning anything — the same
//!   honest pattern as `browser.fetch` (`PRIMECORTEX_CHROMIUM`) and
//!   `voice.transcribe` (`PRIMECORTEX_WHISPER_BIN`+MODEL). A bare
//!   subprocess in a temp dir is **not** a sandbox and is never
//!   presented as one.
//! - Launcher convention: `<sandbox> <workdir>` is spawned with the
//!   snippet interpreter as argv (`<language: python3|node|sh> -c
//!   <code>` semantics are handled by a small built-in prelude per
//!   language — see [`snippet_argv`]). Actually enforcing isolation
//!   (no network, mount namespace, rlimits) is the launcher's job;
//!   this tool additionally guarantees, on its side: a fresh temp
//!   working directory per run (deleted afterwards), a scrubbed
//!   environment, a hard timeout with process-group kill, and capped
//!   output on both streams.
//! - `requires_approval = true`: the host/user approves before any
//!   configured sandbox runs untrusted snippet code, deny-by-default
//!   when no approver is attached.
//!
//! Why env-gating rather than auto-detection: both `bwrap` and
//! `unshare` namespaces need privileges or user-namespace support
//! that vary by host (this dev host has neither usable: `unshare`
//! fails with EPERM, `bwrap` is absent). Auto-falling back to an
//! unsandboxed run would be a security lie; operators who install a
//! sandbox opt in explicitly by naming its launcher.

use super::path::{optional_usize, required_string, truncate_middle};
use super::scrubbed_env;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Env var naming the operator-configured sandbox launcher binary.
pub(crate) const SANDBOX_ENV: &str = "PRIMECORTEX_CODE_SANDBOX";
/// Default per-run timeout (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the per-run timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 300;
/// Output cap per stream (characters), same order as `shell.run`.
const MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on snippet size (bytes).
const MAX_CODE_BYTES: usize = 256 * 1024;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Languages with a built-in local interpreter (name -> argv head).
/// Unknown languages are rejected, never guessed at.
fn language_argv(language: &str) -> Option<(&'static str, &'static str)> {
    match language {
        "python" | "python3" | "py" => Some(("python3", "-c")),
        "sh" | "bash" => Some(("sh", "-c")),
        "node" | "javascript" | "js" => Some(("node", "-e")),
        _ => None,
    }
}

/// The interpreter argv for one snippet run (pure; unit-tested so the
/// dispatch table is pinned without needing any interpreter present).
pub(crate) fn snippet_argv(language: &str, code: &str) -> Option<Vec<String>> {
    let (prog, flag) = language_argv(language)?;
    Some(vec![prog.to_owned(), flag.to_owned(), code.to_owned()])
}

/// Sandbox descriptor from `PRIMECORTEX_CODE_SANDBOX`, honestly
/// `Unsupported` when unset or pointing at a missing file.
pub(crate) fn configured_sandbox() -> Result<String> {
    match std::env::var(SANDBOX_ENV) {
        Ok(value) if !value.trim().is_empty() => {
            let path = value.trim().to_owned();
            if Path::new(&path).exists() {
                Ok(path)
            } else {
                Err(PrimeCortexError::Unsupported(format!(
                    "code.exec: {SANDBOX_ENV}={path:?} does not exist; point it at a \
                     sandbox launcher binary (e.g. a bwrap wrapper) or code.exec stays \
                     disabled"
                )))
            }
        }
        _ => Err(PrimeCortexError::Unsupported(format!(
            "code.exec is not configured: no OS sandbox is available — set {SANDBOX_ENV} \
             to a sandbox launcher binary (e.g. a bwrap wrapper that enforces no-network \
             + filesystem isolation). Without it code.exec refuses to run snippets \
             unsandboxed instead of faking isolation."
        ))),
    }
}

/// Environment for the sandbox launcher + snippet: scrubbed parent env
/// minus secret-looking keys (same policy as `shell.run`), with the
/// shell home/cache variables pinned inside the temp workdir so the
/// snippet cannot write into the operator's real `$HOME`.
fn sandbox_env(workdir: &Path) -> HashMap<String, String> {
    let mut env = scrubbed_env();
    let home = workdir.to_string_lossy().into_owned();
    env.insert("HOME".to_owned(), home.clone());
    env.insert("XDG_CACHE_HOME".to_owned(), format!("{home}/.cache"));
    env.insert("TMPDIR".to_owned(), home);
    env
}

/// `code.exec` — sandboxed snippet execution (approval-gated).
pub struct CodeExecTool;

#[async_trait]
impl Tool for CodeExecTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "code.exec".to_owned(),
            description: "Run a code snippet (python/sh/node) inside an operator-configured OS \
                 sandbox in a fresh temporary directory. Requires approval and \
                 PRIMECORTEX_CODE_SANDBOX naming a sandbox launcher binary; without \
                 one this tool honestly returns Unsupported and runs nothing — it never \
                 executes snippets unsandboxed or fakes isolation. Timeout, env scrubbing \
                 and output caps apply."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Snippet source to run."},
                    "language": {"type": "string", "description": "python (default), sh, or node."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 30, max 300)."}
                },
                "required": ["code"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let code = required_string(&arguments, "code")?;
        if code.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "code.exec `code` must not be empty".to_owned(),
            ));
        }
        if code.len() > MAX_CODE_BYTES {
            return Err(PrimeCortexError::InvalidInput(format!(
                "code.exec `code` is {} bytes, over the {MAX_CODE_BYTES}-byte cap",
                code.len()
            )));
        }
        let language = super::path::optional_string(&arguments, "language")?
            .unwrap_or_else(|| "python".to_owned());
        let Some(argv) = snippet_argv(&language, &code) else {
            return Err(PrimeCortexError::InvalidInput(format!(
                "code.exec: unsupported language {language:?} (expected python, sh, or node)"
            )));
        };
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

        // Fail closed before touching the filesystem or any process:
        // without a configured sandbox nothing runs at all.
        let sandbox = configured_sandbox()?;

        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let workdir: PathBuf =
            std::env::temp_dir().join(format!("primecortex-codeexec-{}-{seq}", std::process::id()));
        tokio::fs::create_dir_all(&workdir)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("code.exec: create workdir: {e}")))?;

        let result = run_sandboxed(&sandbox, &workdir, &argv, timeout_secs).await;

        // The temp workdir is per-run scratch: always clean it up,
        // whatever the snippet did inside it.
        let _ = tokio::fs::remove_dir_all(&workdir).await;
        result
    }
}

/// Spawn `<sandbox> <workdir> <interpreter argv…>`, wait with timeout,
/// kill the process group on expiry (same pattern as `shell.run`).
async fn run_sandboxed(
    sandbox: &str,
    workdir: &Path,
    argv: &[String],
    timeout_secs: u64,
) -> Result<ToolOutput> {
    let mut cmd = tokio::process::Command::new(sandbox);
    cmd.arg(workdir.as_os_str())
        .args(argv)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (key, value) in sandbox_env(workdir) {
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
        .map_err(|e| PrimeCortexError::Tool(format!("code.exec spawn failed: {e}")))?;
    let pid: Option<i32> = child.id().map(|v| v as i32);

    let output =
        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                return Err(PrimeCortexError::Tool(format!("code.exec failed: {e}")));
            }
            Err(_elapsed) => {
                kill_process_tree(pid.unwrap_or(-1));
                return Ok(ToolOutput::ok(serde_json::json!({
                    "exit_code": serde_json::Value::Null,
                    "timed_out": true,
                    "stdout": "",
                    "stderr": format!("snippet timed out after {timeout_secs}s and was killed"),
                    "truncated": false,
                    "sandbox": sandbox,
                })));
            }
        };

    let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
    let (stdout, stdout_cut) = truncate_middle(&stdout_text, MAX_OUTPUT_CHARS);
    let (stderr, stderr_cut) = truncate_middle(&stderr_text, MAX_OUTPUT_CHARS);
    Ok(ToolOutput::ok(serde_json::json!({
        "exit_code": output.status.code(),
        "timed_out": false,
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_cut || stderr_cut,
        "sandbox": sandbox,
    })))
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
#[path = "code_exec_tests.rs"]
mod tests;
