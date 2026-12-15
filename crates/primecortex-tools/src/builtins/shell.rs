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
            // ProcessGroupGuard below additionally SIGKILLs the whole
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

        let (output, timed_out) = match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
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
                let content = with_verify_fields(
                    serde_json::json!({
                        "command": effective_command,
                        "cwd": super::path::relative_display(&base, &workdir),
                        "exit_code": serde_json::Value::Null,
                        "timed_out": true,
                        "stdout": "",
                        "stderr": format!("command timed out after {timeout_secs}s and was killed"),
                        "truncated": false,
                    }),
                    &command,
                    &plan,
                );
                return Ok(ToolOutput::ok(content));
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
        let content = with_verify_fields(
            serde_json::json!({
                "command": effective_command,
                "cwd": super::path::relative_display(&base, &workdir),
                "exit_code": exit_code,
                "timed_out": timed_out,
                "stdout": stdout,
                "stderr": stderr,
                "truncated": stdout_cut || stderr_cut,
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
    while let Some(pos) = value[search..].find("://") {
        let rest = &value[search + pos + 3..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        if let Some(at) = authority.find('@')
            && authority[..at].contains(':')
        {
            return true;
        }
        search += pos + 3;
    }
    false
}

// ---------------------------------------------------------------------------
// Fast verify loop (masterplan 1.6): opt-in, explicit, never silent.
// ---------------------------------------------------------------------------

/// Harness env switch for filtered verify runs (primary documented
/// value: `1`). Read from the harness process environment here in
/// `shell.run`; it is scrubbed from children like every
/// `PRIMECORTEX_*` variable.
const VERIFY_FILTER_ENV: &str = "PRIMECORTEX_VERIFY_FILTER";
/// Harness env switch for the shared cargo target (value = target
/// directory path). Read here in `shell.run` and applied to the
/// child as `CARGO_TARGET_DIR` only when set and non-empty.
const SHARED_CARGO_TARGET_ENV: &str = "PRIMECORTEX_SHARED_CARGO_TARGET";
/// Per-command opt-in marker: a command starting with this prefix is
/// a verify command. The marker itself is consumed before execution;
/// filtering additionally requires [`VERIFY_FILTER_ENV`].
const VERIFY_MARKER: &str = "verify:";

/// Whether a `PRIMECORTEX_VERIFY_FILTER` value enables filtering.
/// Accepts `1` (documented), `true`, `yes`, `on` (trimmed,
/// case-insensitive); everything else — including unset, empty and
/// `0` — means off, i.e. commands run unchanged.
fn verify_filter_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Strip the leading `verify:` marker (after leading whitespace),
/// returning the remainder trimmed of leading whitespace. `None` when
/// the command carries no marker.
fn strip_verify_marker(command: &str) -> Option<&str> {
    command
        .trim_start()
        .strip_prefix(VERIFY_MARKER)
        .map(str::trim_start)
}

/// Whether the (marker-stripped) command uses shell syntax that
/// whitespace tokenisation cannot faithfully reproduce. Such commands
/// are never rewritten — a filtered rewrite must not silently change
/// what the shell would have executed.
fn has_shell_metachars(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '<' | '>' | '$' | '`' | '"' | '\'' | '\\' | '\n' | '\r' | '(' | ')'
        )
    })
}

/// Whether a token names the cargo binary (`cargo` or a path to it).
fn is_cargo_token(token: &str) -> bool {
    token == "cargo" || token.ends_with("/cargo") || token.ends_with("\\cargo")
}

/// Rewrite a simple `cargo test …` invocation to its filtered form,
/// or return `None` when the command is not a simple cargo-test call
/// (different command, shell metacharacters, malformed `-p`).
///
/// Filtered form: `cargo test --lib -p <first package> <rest…>`, or
/// with nextest: `cargo nextest run --lib -p <first package> <rest…>`.
/// `rest` preserves every other argument verbatim (including a
/// trailing `-- …` test-binary section); an existing `--lib` is
/// deduplicated; only the first `-p`/`--package` mention is kept.
fn filtered_cargo_test_command(inner: &str, nextest_available: bool) -> Option<String> {
    if has_shell_metachars(inner) {
        return None;
    }
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    if tokens.len() < 2 || !is_cargo_token(tokens[0]) || tokens[1] != "test" {
        return None;
    }
    let mut package: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 2usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "--" {
            rest.push(tok.to_owned());
            rest.extend(tokens[i + 1..].iter().map(|s| (*s).to_owned()));
            break;
        } else if tok == "-p" || tok == "--package" {
            // Dangling flag: cargo would error; do not guess a rewrite.
            let value = tokens.get(i + 1)?;
            if package.is_none() {
                package = Some((*value).to_owned());
            }
            i += 2;
        } else if let Some(value) = tok.strip_prefix("--package=") {
            if value.is_empty() {
                return None;
            }
            if package.is_none() {
                package = Some(value.to_owned());
            }
            i += 1;
        } else if let Some(value) = tok.strip_prefix("-p=") {
            if value.is_empty() {
                return None;
            }
            if package.is_none() {
                package = Some(value.to_owned());
            }
            i += 1;
        } else if tok.len() > 2 && tok.starts_with("-p") {
            if package.is_none() {
                package = Some(tok[2..].to_owned());
            }
            i += 1;
        } else if tok == "--lib" {
            // Deduplicated: `--lib` is added exactly once below.
            i += 1;
        } else {
            rest.push(tok.to_owned());
            i += 1;
        }
    }
    let mut parts: Vec<String> = if nextest_available {
        vec![
            "cargo".to_owned(),
            "nextest".to_owned(),
            "run".to_owned(),
            "--lib".to_owned(),
        ]
    } else {
        vec!["cargo".to_owned(), "test".to_owned(), "--lib".to_owned()]
    };
    if let Some(pkg) = package {
        parts.push("-p".to_owned());
        parts.push(pkg);
    }
    parts.extend(rest);
    Some(parts.join(" "))
}

/// What `shell.run` will actually execute for one caller command.
struct VerifyPlan {
    /// Command handed to the shell.
    effective: String,
    /// Caller used the `verify:` marker.
    marked: bool,
    /// Effective command is a filtered rewrite of a cargo-test call.
    filtered: bool,
}

/// Plan one `shell.run` execution. Filtering requires BOTH gates:
/// the `verify:` marker on the command AND
/// `PRIMECORTEX_VERIFY_FILTER` enabled. Without the marker the
/// command is byte-identical, whatever the env says; with the marker
/// but without the env (or for non-cargo-test / metacharacter
/// commands) only the marker is consumed and the remainder runs
/// unfiltered.
fn plan_verify_command(raw: &str, filter_enabled: bool, nextest_available: bool) -> VerifyPlan {
    match strip_verify_marker(raw) {
        Some(inner) => {
            if filter_enabled
                && let Some(rewritten) = filtered_cargo_test_command(inner, nextest_available)
            {
                return VerifyPlan {
                    effective: rewritten,
                    marked: true,
                    filtered: true,
                };
            }
            VerifyPlan {
                effective: inner.to_owned(),
                marked: true,
                filtered: false,
            }
        }
        None => VerifyPlan {
            effective: raw.to_owned(),
            marked: false,
            filtered: false,
        },
    }
}

/// Report a verify plan in the tool output. Unmarked commands keep
/// the historical output shape exactly; marked commands additionally
/// name the original command and whether filtering happened, so a
/// rewrite is visible in the result, never silent.
fn with_verify_fields(
    mut content: serde_json::Value,
    original_command: &str,
    plan: &VerifyPlan,
) -> serde_json::Value {
    if plan.marked
        && let Some(obj) = content.as_object_mut()
    {
        obj.insert("verify_marked".to_owned(), serde_json::Value::Bool(true));
        obj.insert(
            "verify_filtered".to_owned(),
            serde_json::Value::Bool(plan.filtered),
        );
        obj.insert(
            "original_command".to_owned(),
            serde_json::Value::String(original_command.to_owned()),
        );
    }
    content
}

/// Apply the shared-target opt-in to a child environment: only a set,
/// non-empty `PRIMECORTEX_SHARED_CARGO_TARGET` value sets
/// `CARGO_TARGET_DIR` on the child (replacing any inherited value for
/// that child — that replacement is exactly what setting the opt-in
/// asks for, and it is documented in the tool description). Without
/// it the environment passes through unchanged.
fn with_shared_cargo_target(
    mut env: HashMap<String, String>,
    shared: Option<&str>,
) -> HashMap<String, String> {
    if let Some(value) = shared.map(str::trim).filter(|v| !v.is_empty()) {
        env.insert("CARGO_TARGET_DIR".to_owned(), value.to_owned());
    }
    env
}

/// Whether `path_var` (a `PATH`-style list) contains an entry for
/// which `exists` finds `name`. The predicate is injected so the
/// search itself is testable without touching the filesystem.
fn path_contains_executable(
    path_var: Option<&std::ffi::OsStr>,
    name: &str,
    mut exists: impl FnMut(&std::path::Path) -> bool,
) -> bool {
    let Some(path_var) = path_var else {
        return false;
    };
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| exists(&dir.join(name)))
}

/// Whether a `cargo-nextest` executable is available on the harness
/// `PATH` (presence probe only; the binary is never invoked here).
fn nextest_available() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        path_contains_executable(Some(&path), "cargo-nextest", is_executable_file)
    })
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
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
    ];
    if SUBSTRING_NEEDLES
        .iter()
        .any(|needle| upper.contains(needle))
    {
        return true;
    }
    // Word-bounded needles: guard against false positives like
    // `MONKEY` / `TURKEY` / `KEYBOARD_LAYOUT`.
    const WORD_NEEDLES: &[&str] = &["KEY", "AUTH", "SESSION"];
    WORD_NEEDLES
        .iter()
        .any(|needle| contains_word(&upper, needle))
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
