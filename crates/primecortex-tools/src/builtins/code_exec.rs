//! `code.exec` — run code snippets inside a real OS sandbox, with
//! honest `Unsupported` when no isolation is available.
//!
//! Safety contract (no fake execution, ever):
//! - The snippet runs only through a *probed* sandbox backend, resolved
//!   in this order:
//!   1. `PRIMECORTEX_CODE_SANDBOX` naming an existing launcher binary
//!      (`<launcher> <workdir> <interpreter argv…>` — the operator's
//!      launcher owns isolation, e.g. a `bwrap` wrapper).
//!   2. Built-in Linux `unshare` (user+mount+pid+net namespaces): the
//!      binary is probed at runtime (`unshare -r -n true`); when the
//!      probe fails (EPERM on hosts without user-namespace rights) the
//!      backend is skipped, never faked.
//!   3. Built-in `bwrap` (bubblewrap) when the binary is on `PATH`
//!      (honest `Unsupported` while absent — never installed here).
//!   4. Fallback restrictions that need no helper binary: temp CWD +
//!      scrubbed env + `libc` rlimits (`RLIMIT_CPU`/`RLIMIT_FSIZE`/
//!      `RLIMIT_NPROC`) applied in `pre_exec` + a hard timeout with
//!      process-group kill. This path additionally requires the
//!      namespace probe for its network guarantee when networking must
//!      be denied: **without** any namespace-capable backend, a snippet
//!      that denies network permission (`allow_net = false`, the
//!      default) is refused with `Unsupported` instead of run
//!      unsandboxed. `allow_net = true` on the fallback path is an
//!      explicit operator-approved risk downgrade (still rlimited,
//!      timeout-bound, env-scrubbed, temp-CWD-confined) and is reported
//!      as such in the tool output (`isolation: "rlimit_fallback"`);
//!      it additionally requires
//!      `PRIMECORTEX_CODE_EXEC_ALLOW_UNSANDBOXED=1` in the operator
//!      environment — a model-supplied `allow_net=true` alone never
//!      suffices to run code with no kernel isolation.
//! - With no backend at all the tool returns `Unsupported` *before*
//!   writing or spawning anything — the same honest pattern as
//!   `browser.fetch` (`PRIMECORTEX_CHROMIUM`). A bare subprocess is
//!   never presented as a sandbox.
//! - `requires_approval = true`: deny-by-default when no approver is
//!   attached (core loop contract), on every backend.
//!
//! Trade-offs / residual risks (honest): rlimits bound CPU time, file
//! size and process count and the temp CWD confines relative writes,
//! but the fallback child still runs as the operator's UID with full
//! read access to that UID's files (absolute paths are not blocked),
//! no seccomp and no mount isolation. Only the namespace/bwrap/launcher
//! backends provide kernel-level network/filesystem isolation; even
//! those are not a replacement for a real container/VM boundary for
//! hostile code. See `docs/THREAT-MODEL.md`.

use super::path::{optional_bool, optional_usize, required_string};
use super::scrubbed_env;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Env var naming the operator-configured sandbox launcher binary.
pub(crate) const SANDBOX_ENV: &str = "PRIMECORTEX_CODE_SANDBOX";
/// Operator opt-in for the unsandboxed rlimit fallback: only the
/// exact value `1` permits `allow_net=true` snippets to run without
/// a kernel-isolating backend. Read from the harness environment,
/// never from tool arguments (the model controls `allow_net`, the
/// operator controls this).
pub(crate) const UNSANDBOXED_ENV: &str = "PRIMECORTEX_CODE_EXEC_ALLOW_UNSANDBOXED";
/// Default per-run timeout (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the per-run timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 300;
// Per-stream output budget lives centrally in `super::shape_stream_output`
// (8000 visible chars head+tail; Cargo JSON diagnostics from a `sh`
// snippet running cargo are shaped to structured lines first). Shaping
// is presentation only — exit codes are reported unchanged.
/// Hard cap on snippet size (bytes).
const MAX_CODE_BYTES: usize = 256 * 1024;
/// `RLIMIT_CPU` for fallback runs (seconds; a hard SIGXCPU bound on
/// top of the wall-clock timeout).
#[cfg(unix)]
const FALLBACK_CPU_LIMIT_SECS: u64 = MAX_TIMEOUT_SECS;
/// `RLIMIT_FSIZE` for fallback runs (bytes per written file).
#[cfg(unix)]
const FALLBACK_FSIZE_BYTES: u64 = 64 * 1024 * 1024;
/// `RLIMIT_NPROC` ceiling for fallback runs (additional processes for
/// the operator UID; lenient so interpreters that spawn workers still
/// run, tight enough to bound fork bombs relative to the host count).
#[cfg(all(unix, target_os = "linux"))]
const FALLBACK_NPROC: u64 = 256;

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

/// How a snippet run will be isolated. Resolved *before* anything is
/// written or spawned; [`SandboxBackend::None`] means honest refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SandboxBackend {
    /// Operator launcher from `PRIMECORTEX_CODE_SANDBOX` (exists on disk).
    Launcher(String),
    /// Built-in `unshare` user+mount+pid+net namespaces (probe passed).
    /// `allow_net` keeps the network namespace shared when true.
    Unshare {
        /// Path/name of the `unshare` binary.
        binary: String,
        /// Whether the snippet may use the network.
        allow_net: bool,
    },
    /// Built-in `bwrap` (bubblewrap) on `PATH`; network shared only
    /// when `allow_net` (otherwise `--unshare-net`).
    Bwrap {
        /// Path/name of the `bwrap` binary.
        binary: String,
        /// Whether the snippet may use the network.
        allow_net: bool,
    },
    /// Fallback: rlimits + temp CWD + scrubbed env, no kernel
    /// namespaces. Only reachable with `allow_net = true`.
    FallbackRlimit {
        /// Whether the snippet may use the network (always true here).
        allow_net: bool,
    },
    /// No isolation available; refuse with `Unsupported`.
    None {
        /// Why, naming every checked mechanism.
        reason: String,
    },
}

impl SandboxBackend {
    /// Stable label reported in tool output.
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            SandboxBackend::Launcher(_) => "launcher",
            SandboxBackend::Unshare { .. } => "unshare_namespaces",
            SandboxBackend::Bwrap { .. } => "bwrap",
            SandboxBackend::FallbackRlimit { .. } => "rlimit_fallback",
            SandboxBackend::None { .. } => "none",
        }
    }
}

/// Find an executable by name on `PATH` (no shell involved).
fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Probe a namespace-capable helper: `<binary> -r -n true` must exit 0
/// (new user namespace that maps us to root + a fresh network
/// namespace, then run `true`). Any failure (missing binary, EPERM)
/// means "not usable here" — the honest outcome is to skip the
/// backend, never to claim isolation.
fn probe_namespace_helper(binary: &Path) -> bool {
    let status = std::process::Command::new(binary)
        .args(["-r", "-n", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success())
}

/// Probe `bwrap`: `--version` must exit 0.
fn probe_bwrap(binary: &Path) -> bool {
    let status = std::process::Command::new(binary)
        .args(["--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success())
}

fn unsupported_launcher(path: &str) -> PrimeCortexError {
    PrimeCortexError::Unsupported(format!(
        "code.exec: {SANDBOX_ENV}={path:?} does not exist; point it at a \
         sandbox launcher binary (e.g. a bwrap wrapper) or unset {SANDBOX_ENV} \
         to use the built-in sandbox backends"
    ))
}

/// Resolve the sandbox backend for one run.
///
/// `allow_net = false` (default) requires a network-isolating backend
/// (launcher, probed `unshare`, probed `bwrap`); the rlimit fallback
/// refuses. `allow_net = true` additionally permits the fallback —
/// but only when the operator set [`UNSANDBOXED_ENV`] to `1`.
pub(crate) fn resolve_backend(allow_net: bool) -> SandboxBackend {
    let unshare = find_on_path("unshare");
    let unshare_probe = unshare.as_deref().is_some_and(probe_namespace_helper);
    let bwrap = find_on_path("bwrap");
    let bwrap_probe = bwrap.as_deref().is_some_and(probe_bwrap);
    resolve_backend_inner(
        std::env::var(SANDBOX_ENV).ok(),
        unshare,
        bwrap,
        unshare_probe,
        bwrap_probe,
        allow_net,
        unsandboxed_fallback_allowed(std::env::var(UNSANDBOXED_ENV).ok().as_deref()),
    )
}

/// Whether an operator env value permits the unsandboxed rlimit
/// fallback. Only the exact value `1` (trimmed) counts.
fn unsandboxed_fallback_allowed(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1"))
}

/// Pure resolution core (discovery + probe outcomes injected for tests:
/// `unshare_probe`/`bwrap_probe` stand in for the real binary probes).
fn resolve_backend_inner(
    launcher_env: Option<String>,
    unshare: Option<PathBuf>,
    bwrap: Option<PathBuf>,
    unshare_probe: bool,
    bwrap_probe: bool,
    allow_net: bool,
    unsandboxed_allowed: bool,
) -> SandboxBackend {
    if let Some(value) = launcher_env
        && !value.trim().is_empty()
    {
        let path = value.trim().to_owned();
        if Path::new(&path).exists() {
            return SandboxBackend::Launcher(path);
        }
        // A configured-but-missing launcher is a hard error surfaced by
        // the caller (it must not silently downgrade to a weaker
        // backend the operator did not ask for).
        return SandboxBackend::None {
            reason: format!("__LAUNCHER_MISSING__:{path}"),
        };
    }
    if let Some(binary) = &unshare
        && unshare_probe
    {
        return SandboxBackend::Unshare {
            binary: binary.to_string_lossy().into_owned(),
            allow_net,
        };
    }
    if let Some(binary) = &bwrap
        && bwrap_probe
    {
        return SandboxBackend::Bwrap {
            binary: binary.to_string_lossy().into_owned(),
            allow_net,
        };
    }
    if allow_net && unsandboxed_allowed && cfg!(unix) {
        return SandboxBackend::FallbackRlimit { allow_net };
    }
    let unshare_note = match &unshare {
        Some(p) if !unshare_probe => format!(
            "unshare at {} failed its namespace probe (needs user-namespace rights)",
            p.display()
        ),
        Some(p) => format!("unshare at {} is unusable", p.display()),
        None => "unshare not found on PATH".to_owned(),
    };
    let bwrap_note = match &bwrap {
        Some(p) if !bwrap_probe => format!("bwrap at {} failed its probe", p.display()),
        Some(p) => format!("bwrap at {} is unusable", p.display()),
        None => "bwrap not found on PATH".to_owned(),
    };
    let net_note = if allow_net && cfg!(unix) && !unsandboxed_allowed {
        format!(
            "rlimit fallback refused: allow_net=true without a kernel-isolating \
             backend would run the snippet unsandboxed (rlimits only); the \
             operator must set {UNSANDBOXED_ENV}=1 to permit that downgrade"
        )
    } else if allow_net {
        "rlimit fallback unavailable on this platform".to_owned()
    } else {
        "rlimit fallback refused because allow_net=false needs a \
         network-isolating backend (pass allow_net=true only for \
         explicitly approved networked runs)"
            .to_owned()
    };
    SandboxBackend::None {
        reason: format!(
            "code.exec has no usable OS sandbox on this host: {unshare_note}; \
             {bwrap_note}; {net_note}. Install bubblewrap, grant user-namespace \
             rights for unshare, or set {SANDBOX_ENV} to a sandbox launcher. \
             Refusing to run the snippet unsandboxed instead of faking isolation."
        ),
    }
}

/// Convert a resolved backend into the run result: `None` becomes the
/// honest `Unsupported` error (naming the missing launcher path when a
/// configured launcher does not exist).
fn backend_or_unsupported(backend: SandboxBackend) -> Result<SandboxBackend> {
    match backend {
        SandboxBackend::None { reason } => {
            if let Some(path) = reason.strip_prefix("__LAUNCHER_MISSING__:") {
                Err(unsupported_launcher(path))
            } else {
                Err(PrimeCortexError::Unsupported(reason))
            }
        }
        other => Ok(other),
    }
}

/// Back-compat helper: the configured launcher path when one exists
/// (kept for existing callers/tests; new code uses [`resolve_backend`]).
#[allow(dead_code)]
pub(crate) fn configured_sandbox() -> Result<String> {
    match backend_or_unsupported(resolve_backend(false))? {
        SandboxBackend::Launcher(path) => Ok(path),
        _ => Err(PrimeCortexError::Unsupported(format!(
            "code.exec: no {SANDBOX_ENV} launcher configured"
        ))),
    }
}

/// Environment for the snippet: scrubbed parent env minus secret-looking
/// keys (same policy as `shell.run`), with the shell home/cache variables
/// pinned inside the temp workdir so the snippet cannot write into the
/// operator's real `$HOME`.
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
            description: "Run a code snippet (python/sh/node) inside a real OS sandbox in a \
                 fresh private temporary directory (unique, mode 0700). Requires approval. \
                 Sandbox backends (probed at \
                 runtime, in order): an operator launcher named by PRIMECORTEX_CODE_SANDBOX, \
                 built-in Linux unshare namespaces (user+mount+pid+net), built-in bwrap when \
                 present, or — only with allow_net=true AND \
                 PRIMECORTEX_CODE_EXEC_ALLOW_UNSANDBOXED=1 set by the \
                 operator — an rlimit-limited fallback \
                 (CPU/file-size/process caps, temp CWD, scrubbed env; no kernel namespaces, \
                 reported as isolation=rlimit_fallback). With no usable backend (or \
                 allow_net=false without a network-isolating backend) this tool honestly \
                 returns Unsupported and runs nothing — it never executes snippets \
                 unsandboxed or fakes isolation. Timeout, env scrubbing and output caps apply."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Snippet source to run."},
                    "language": {"type": "string", "description": "python (default), sh, or node."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 30, max 300)."},
                    "allow_net": {"type": "boolean", "description": "Allow network access (default false). False requires a network-isolating sandbox backend; true also permits the rlimit fallback backend when the operator set PRIMECORTEX_CODE_EXEC_ALLOW_UNSANDBOXED=1."}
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
        let allow_net = optional_bool(&arguments, "allow_net", false)?;

        // Fail closed before touching the filesystem or any process:
        // resolve (and probe) the backend first.
        let backend = backend_or_unsupported(resolve_backend(allow_net))?;

        // Unique private temp workdir (mode 0700, collision-retrying):
        // a predictable name in a shared temp dir could be pre-planted
        // (symlink) by another local user.
        let workdir: PathBuf =
            super::proc::create_private_temp_dir_mapped("primecortex-codeexec", "code.exec")?;

        let result = run_sandboxed(&backend, &workdir, &argv, timeout_secs).await;

        // The temp workdir is per-run scratch: always clean it up,
        // whatever the snippet did inside it.
        let _ = tokio::fs::remove_dir_all(&workdir).await;
        result
    }
}

/// Build the full argv for one backend (pure; unit-tested).
///
/// - Launcher: `<launcher> <workdir> <argv…>` (unchanged convention).
/// - Unshare: `unshare [-r] [-m] [-n] [-p -f] -- <argv…>` — user
///   namespace mapping the invoking user to root (`-r`), fresh mount
///   namespace, PID namespace with fork, and a fresh network namespace
///   unless `allow_net`. `--mount-proc` is intentionally not used; the
///   snippet runs with CWD in the temp workdir (`/proc` stays the host
///   view — documented residual risk).
/// - Bwrap: `bwrap --ro-bind / / --dev /dev --proc /proc
///   [--unshare-net] --bind <workdir> <workdir> --chdir <workdir>
///   -- <argv…>` (writable view is only the workdir bind).
/// - Fallback: `<argv…>` directly (rlimits applied in `pre_exec`).
pub(crate) fn backend_argv(
    backend: &SandboxBackend,
    workdir: &Path,
    argv: &[String],
) -> Vec<String> {
    match backend {
        SandboxBackend::Launcher(launcher) => {
            let mut out = vec![launcher.clone(), workdir.to_string_lossy().into_owned()];
            out.extend(argv.iter().cloned());
            out
        }
        SandboxBackend::Unshare { binary, allow_net } => {
            let mut out = vec![binary.clone(), "-r".to_owned(), "-m".to_owned()];
            if !allow_net {
                out.push("-n".to_owned());
            }
            out.push("-p".to_owned());
            out.push("-f".to_owned());
            out.push("--".to_owned());
            out.extend(argv.iter().cloned());
            out
        }
        SandboxBackend::Bwrap { binary, allow_net } => {
            let wd = workdir.to_string_lossy().into_owned();
            let mut out = vec![
                binary.clone(),
                "--ro-bind".to_owned(),
                "/".to_owned(),
                "/".to_owned(),
                "--dev".to_owned(),
                "/dev".to_owned(),
                "--proc".to_owned(),
                "/proc".to_owned(),
            ];
            if !allow_net {
                out.push("--unshare-net".to_owned());
            }
            out.extend([
                "--bind".to_owned(),
                wd.clone(),
                wd.clone(),
                "--chdir".to_owned(),
                wd,
                "--".to_owned(),
            ]);
            out.extend(argv.iter().cloned());
            out
        }
        SandboxBackend::FallbackRlimit { .. } => argv.to_vec(),
        SandboxBackend::None { .. } => Vec::new(),
    }
}

/// Spawn the backend argv, wait with timeout, kill the process group on
/// expiry (same pattern as `shell.run`). Fallback runs additionally
/// get rlimits via `pre_exec`.
async fn run_sandboxed(
    backend: &SandboxBackend,
    workdir: &Path,
    argv: &[String],
    timeout_secs: u64,
) -> Result<ToolOutput> {
    let full_argv = backend_argv(backend, workdir, argv);
    let Some((prog, rest)) = full_argv.split_first() else {
        return Err(PrimeCortexError::Unsupported(
            "code.exec: no sandbox backend (internal: empty argv)".to_owned(),
        ));
    };
    #[cfg(unix)]
    let apply_rlimits = matches!(backend, SandboxBackend::FallbackRlimit { .. });
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(rest)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        // Cancel path: see shell.run — kill_on_drop kills the leader
        // when the awaiting future is dropped; collect_capped's
        // ProcessGroupGuard SIGKILLs the whole group.
        .kill_on_drop(true);
    for (key, value) in sandbox_env(workdir) {
        cmd.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY (process-group + optional rlimits): `pre_exec` only
        // calls `setpgid` (via `proc::setpgid_self`) and, for the
        // fallback backend, `setrlimit` with stack-local constant
        // structs — all async-signal-safe syscalls; no Rust object
        // state is touched.
        unsafe {
            cmd.as_std_mut().pre_exec(move || {
                if super::proc::setpgid_self() != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if apply_rlimits {
                    apply_fallback_rlimits()?;
                }
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("code.exec spawn failed: {e}")))?;
    // Capped concurrent drain (proc::collect_capped): timeout kills
    // the whole process tree and returns the partial head+tail
    // capture; dropping this future (cancel) trips the internal
    // group guard plus kill_on_drop.
    let capped = match super::proc::collect_capped(
        child,
        super::proc::CapConfig::new(Duration::from_secs(timeout_secs)),
    )
    .await
    {
        Ok(capped) => capped,
        Err(super::proc::ProcError::Spawn(e)) => {
            return Err(PrimeCortexError::Tool(format!(
                "code.exec spawn failed: {e}"
            )));
        }
        Err(super::proc::ProcError::Wait(e)) => {
            return Err(PrimeCortexError::Tool(format!("code.exec failed: {e}")));
        }
    };

    let stdout_text = String::from_utf8_lossy(&capped.stdout).into_owned();
    let stderr_text = String::from_utf8_lossy(&capped.stderr).into_owned();
    let (stdout, stdout_cut) = super::shape_stream_output(&stdout_text);
    let (stderr, stderr_cut) = super::shape_stream_output(&stderr_text);
    let stderr = if capped.timed_out && stderr.is_empty() {
        format!("snippet timed out after {timeout_secs}s and was killed")
    } else {
        stderr
    };
    Ok(ToolOutput::ok(serde_json::json!({
        "exit_code": capped.status.code(),
        "timed_out": capped.timed_out,
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_cut || stderr_cut || capped.truncated(),
        "sandbox": sandbox_label(backend),
        "isolation": backend.kind(),
    })))
}

/// Human-readable backend label for tool output.
fn sandbox_label(backend: &SandboxBackend) -> String {
    match backend {
        SandboxBackend::Launcher(path) => format!("launcher:{path}"),
        SandboxBackend::Unshare { binary, allow_net } => {
            format!("unshare:{binary} allow_net={allow_net}")
        }
        SandboxBackend::Bwrap { binary, allow_net } => {
            format!("bwrap:{binary} allow_net={allow_net}")
        }
        SandboxBackend::FallbackRlimit { allow_net } => {
            format!("rlimit_fallback allow_net={allow_net}")
        }
        SandboxBackend::None { .. } => "none".to_owned(),
    }
}

/// Apply fallback rlimits in the child (`pre_exec` context; only plain
/// stack values and syscalls). Raw FFI declarations of the stable
/// POSIX `setrlimit` (this crate deliberately adds no direct `libc`
/// dependency; the syscall surface is identical).
#[cfg(unix)]
fn apply_fallback_rlimits() -> std::io::Result<()> {
    // POSIX `struct rlimit { rlim_cur, rlim_max }` of `rlim_t`
    // (u64 on 64-bit Linux/macOS). Built entirely on the child's stack.
    #[repr(C)]
    struct RawRlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    unsafe extern "C" {
        fn setrlimit(resource: i32, rlim: *const RawRlimit) -> i32;
    }
    // Resource numbers are stable POSIX/Linux constants:
    // RLIMIT_CPU = 0, RLIMIT_FSIZE = 1, RLIMIT_NPROC = 6 (Linux;
    // identical on macOS/BSD for CPU and FSIZE; NPROC is Linux-only
    // here, hence the platform gate below).
    const RLIMIT_CPU: i32 = 0;
    const RLIMIT_FSIZE: i32 = 1;
    #[cfg(target_os = "linux")]
    const RLIMIT_NPROC: i32 = 6;
    let set = |resource: i32, value: u64| -> std::io::Result<()> {
        let limit = RawRlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        // SAFETY: `limit` outlives the call; `setrlimit` only reads it.
        let rc = unsafe { setrlimit(resource, &limit) };
        if rc != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    set(RLIMIT_CPU, FALLBACK_CPU_LIMIT_SECS)?;
    set(RLIMIT_FSIZE, FALLBACK_FSIZE_BYTES)?;
    #[cfg(target_os = "linux")]
    set(RLIMIT_NPROC, FALLBACK_NPROC)?;
    Ok(())
}

#[cfg(test)]
#[path = "code_exec_tests.rs"]
mod tests;
