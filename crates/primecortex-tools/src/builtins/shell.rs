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
//!
//! Fast verify loop (masterplan 1.6, opt-in and honest — no silent
//! rewriting of user commands):
//! - A command starting with the `verify:` marker has that marker
//!   consumed before execution (the output reports the original
//!   command in that case). Nothing else about the command changes
//!   by default: an unmarked `cargo test -p x` runs byte-identical.
//! - Only when BOTH the marker is present AND
//!   `PRIMECORTEX_VERIFY_FILTER=1` is set in the harness environment
//!   is a simple `cargo test` command rewritten to a filtered run:
//!   `cargo nextest run --lib -p <first package>` when a
//!   `cargo-nextest` executable is on `PATH`, otherwise
//!   `cargo test --lib -p <first package>`. Other arguments are
//!   preserved verbatim; only the first `-p`/`--package` mention is
//!   kept. Commands with shell metacharacters are never rewritten.
//!   Filtered runs never replace a full unfiltered run (final gate);
//!   prefer `cargo check` before `cargo test`.
//! - Persistent shared target: only when
//!   `PRIMECORTEX_SHARED_CARGO_TARGET` is set (non-empty) do
//!   `shell.run` children get `CARGO_TARGET_DIR` set to its value.
//!   Without it, an inherited `CARGO_TARGET_DIR` passes through
//!   unchanged — the user's environment is never silently
//!   overwritten.
//! - `cargo check` output already flows through the pc13
//!   diagnostics shaping (`super::shape_stream_output`), so check
//!   output stays short and structured when emitted as JSON.

use super::path::{optional_string, optional_usize, required_string, resolve_confined};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

/// Fast-verify machinery lives in [`super::shell_verify`] (B17 split);
/// re-exported here so `shell.run` and its tests keep the old paths.
pub(crate) use super::shell_verify::*;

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
            description: "Run a foreground shell command in the workspace (secret env vars \
                 scrubbed; output truncated). Unmarked commands run byte-identical; `verify:` \
                 prefix enables filtered cargo runs only with PRIMECORTEX_VERIFY_FILTER=1 \
                 (filtered runs never replace a full test run; prefer `cargo check` before \
                 `cargo test`). Honors PRIMECORTEX_SHARED_CARGO_TARGET when set."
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

        // Fast-verify plan (see module docs): the effective command is
        // byte-identical to the caller's unless BOTH the `verify:` marker
        // and PRIMECORTEX_VERIFY_FILTER=1 opt in to filtering.
        let plan = plan_verify_command(
            &command,
            verify_filter_enabled(std::env::var(VERIFY_FILTER_ENV).ok().as_deref()),
            nextest_available(),
        );
        let effective_command = plan.effective.clone();

        let sandbox = super::sandbox::SandboxBackend::from_env()?;
        if !matches!(sandbox, super::sandbox::SandboxBackend::Local) {
            let sb = sandbox
                .execute(
                    &effective_command,
                    &workdir,
                    Duration::from_secs(timeout_secs),
                )
                .await?;
            let (stdout, stdout_cut) = super::shape_stream_output(&sb.stdout);
            let (stderr, stderr_cut) = super::shape_stream_output(&sb.stderr);
            let content = with_verify_fields(
                serde_json::json!({
                    "command": effective_command,
                    "cwd": super::path::relative_display(&base, &workdir),
                    "exit_code": sb.exit_code,
                    "timed_out": sb.timed_out,
                    "stdout": stdout,
                    "stderr": stderr,
                    "truncated": stdout_cut || stderr_cut,
                    "sandbox": sb.backend,
                }),
                &command,
                &plan,
            );
            return Ok(ToolOutput::ok(content));
        }

        let mut cmd = shell_command(&effective_command);
        cmd.current_dir(&workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            // Cancel path: dropping this future (agent cancel) drops
            // the child, and tokio then kills the leader. The
            // proc::run_capped guard additionally SIGKILLs the whole
            // group (grandchildren included) on drop.
            .kill_on_drop(true);
        // Shared cargo target is set on the child ONLY when the operator
        // explicitly configured PRIMECORTEX_SHARED_CARGO_TARGET; without
        // it the scrubbed (inherited) environment passes through unchanged.
        let child_env = with_shared_cargo_target(
            scrubbed_env(),
            std::env::var(SHARED_CARGO_TARGET_ENV).ok().as_deref(),
        );
        for (key, value) in child_env {
            cmd.env(key, value);
        }
        // Capped concurrent drain (proc::run_capped): process-group
        // spawn, head+tail byte cap enforced while reading, timeout
        // kills the whole tree; dropping this future (agent cancel)
        // trips the internal ProcessGroupGuard + kill_on_drop.
        let capped = match super::proc::run_capped(
            cmd,
            super::proc::CapConfig::new(Duration::from_secs(timeout_secs)),
        )
        .await
        {
            Ok(capped) => capped,
            Err(super::proc::ProcError::Spawn(e)) => {
                return Err(PrimeCortexError::Tool(format!(
                    "shell.run spawn failed: {e}"
                )));
            }
            Err(super::proc::ProcError::Wait(e)) => {
                return Err(PrimeCortexError::Tool(format!("shell.run failed: {e}")));
            }
        };

        let stdout_text = String::from_utf8_lossy(&capped.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&capped.stderr).into_owned();
        let (stdout, stdout_cut) = super::shape_stream_output(&stdout_text);
        let (stderr, stderr_cut) = super::shape_stream_output(&stderr_text);
        let stderr = if capped.timed_out && stderr.is_empty() {
            format!("command timed out after {timeout_secs}s and was killed")
        } else {
            stderr
        };
        let exit_code = capped.status.code();
        let content = with_verify_fields(
            serde_json::json!({
                "command": effective_command,
                "cwd": super::path::relative_display(&base, &workdir),
                "exit_code": exit_code,
                "timed_out": capped.timed_out,
                "stdout": stdout,
                "stderr": stderr,
                "truncated": stdout_cut || stderr_cut || capped.truncated(),
            }),
            &command,
            &plan,
        );
        Ok(ToolOutput::ok(content))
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
    scrubbed_env_from(std::env::vars_os())
}

/// [`scrubbed_env`] over an explicit variable source (testable without
/// mutating the process environment).
fn scrubbed_env_from<I>(vars: I) -> HashMap<String, String>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    vars.into_iter()
        .filter_map(|(k, v)| {
            let key = k.to_string_lossy().into_owned();
            let value = v.to_string_lossy().into_owned();
            if is_secret_key(&key) || value_has_credentialed_url(&value) {
                None
            } else {
                Some((key, value))
            }
        })
        .collect()
}

/// Whether a value embeds credentials as `scheme://user:password@host`
/// (any `://` authority whose userinfo contains a `:` password part).
/// Passwordless URLs (`https://user@host/…`) are not secret-bearing.
fn value_has_credentialed_url(value: &str) -> bool {
    let mut search = 0usize;
    // SAFETY-UTF8: `search` only ever lands just past `://` per `find`.
    #[allow(clippy::string_slice)]
    let find_from = |from: usize| value[from..].find("://");
    while let Some(pos) = find_from(search) {
        // SAFETY-UTF8: `search + pos + 3` crosses the ASCII `://`.
        #[allow(clippy::string_slice)]
        let rest = &value[search + pos + 3..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        // SAFETY-UTF8: `end` per `find` in `rest`.
        #[allow(clippy::string_slice)]
        let authority = &rest[..end];
        if let Some(at) = authority.find('@') {
            // SAFETY-UTF8: `at` is a boundary in `authority` per `find`.
            #[allow(clippy::string_slice)]
            let userinfo = &authority[..at];
            if userinfo.contains(':') {
                return true;
            }
        }
        search += pos + 3;
    }
    false
}

/// Whether an environment variable name must be scrubbed before a
/// child inherits the environment. Covers:
///
/// - harness-internal prefixes (`PRIMECORTEX_`, `DIRIGENT_`);
/// - loader/interpreter injection vars (`LD_PRELOAD`,
///   `LD_LIBRARY_PATH`, `LD_AUDIT`, `DYLD_*`, `BASH_ENV`, `ENV`,
///   `NODE_OPTIONS`, `PYTHONSTARTUP`, `PYTHONPATH`, `PERL5OPT`,
///   `RUBYOPT`) — a child-controlled loader/interpreter hook must
///   never ride along with the scrubbed environment;
/// - connection-string names: `DATABASE_URL`, `*_DSN`, `PGPASSWORD`,
///   `MYSQL_PWD`, `REDIS_URL`, `KUBECONFIG`, `SSH_AUTH_SOCK`,
///   `GOOGLE_APPLICATION_CREDENTIALS`, any `AWS_*`, and
///   `npm_config_*authtoken`;
/// - substring needles `PASSWORD` / `PASSWD` / `SECRET` / `TOKEN` /
///   `CREDENTIAL` / `PRIVATE` anywhere in the name;
/// - word-bounded needles `KEY` / `AUTH` / `SESSION` (delimited by
///   `_` or string edges), so `MONKEY` / `TURKEY` / `KEYBOARD_LAYOUT`
///   stay false positives-free.
///
/// Values carrying `scheme://user:password@` URLs are dropped by
/// [`scrubbed_env_from`] on top of this name check.
pub fn is_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if upper.starts_with("PRIMECORTEX_") || upper.starts_with("DIRIGENT_") {
        return true;
    }
    // Loader/interpreter injection: exact names plus the DYLD_ family.
    if upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "LD_AUDIT"
                | "BASH_ENV"
                | "ENV"
                | "NODE_OPTIONS"
                | "PYTHONSTARTUP"
                | "PYTHONPATH"
                | "PERL5OPT"
                | "RUBYOPT"
        )
    {
        return true;
    }
    // Explicit connection-string / credential-file names.
    if matches!(
        upper.as_str(),
        "DATABASE_URL"
            | "PGPASSWORD"
            | "PGPASSFILE"
            | "MYSQL_PWD"
            | "REDIS_URL"
            | "KUBECONFIG"
            | "SSH_AUTH_SOCK"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "DSN"
    ) || upper.ends_with("_DSN")
        || upper.ends_with("DATABASE_URL")
        || upper.starts_with("AWS_")
        || (upper.starts_with("NPM_CONFIG_") && upper.contains("AUTHTOKEN"))
    {
        return true;
    }
    // Substring needles: any occurrence counts (PGPASSWORD, …).
    const SUBSTRING_NEEDLES: &[&str] = &[
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "TOKEN",
        "CREDENTIAL",
        "PRIVATE",
        // Concatenated API-key names (`*_APIKEY`) miss the
        // word-bounded KEY needle; askpass/lessopen vars name a
        // command a child process would execute.
        "APIKEY",
        "ASKPASS",
        "LESSOPEN",
    ];
    if SUBSTRING_NEEDLES
        .iter()
        .any(|needle| upper.contains(needle))
    {
        return true;
    }
    // Word-bounded needles: guard against false positives like
    // `MONKEY` / `TURKEY` / `KEYBOARD_LAYOUT`.
    const WORD_NEEDLES: &[&str] = &["KEY", "AUTH", "SESSION", "PASS"];
    WORD_NEEDLES
        .iter()
        .any(|needle| contains_word(&upper, needle))
}

/// Whether `haystack` contains `needle` bounded by `_` or string edges.
fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut search = 0usize;
    while let Some(pos) = {
        // FIXED (T50): `search = start + 1` can land inside a multi-byte
        // char; floor to a boundary and keep offsets consistent.
        let from = primecortex_types::text::floor_char_boundary(haystack, search);
        // SAFETY-UTF8: `from` is a boundary by construction.
        #[allow(clippy::string_slice)]
        let hay_slice = &haystack[from..];
        hay_slice.find(needle).map(|rel| from + rel)
    } {
        let start = pos;
        let end = start + needle.len();
        let before_ok = start == 0 || haystack.as_bytes().get(start - 1) == Some(&b'_');
        let after_ok = end == haystack.len() || haystack.as_bytes().get(end) == Some(&b'_');
        if before_ok && after_ok {
            return true;
        }
        // Advance past the matched char, not +1 byte (see above).
        // SAFETY-UTF8: `start` is a match boundary per `find`.
        #[allow(clippy::string_slice)]
        let tail = &haystack[start..];
        search = start + tail.chars().next().map_or(1, |c| c.len_utf8());
    }
    false
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
