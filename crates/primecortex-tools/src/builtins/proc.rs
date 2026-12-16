//! Shared process execution helpers: process-group spawn/kill and
//! bounded-output capture (`run_capped`) for every tool that spawns a
//! local binary.
//!
//! - [`configure_process_group`] puts a `tokio` child in its own
//!   process group (Unix `setpgid` in `pre_exec`); [`kill_tree`] /
//!   [`signal_process_group`] signal the whole group behind a
//!   `pid > 1` guard, so a missing pid can never signal init or
//!   broadcast (`kill(-1)`). On Windows the group signal falls back
//!   to `taskkill /T` (destroying the tree), which is the closest
//!   available equivalent.
//! - [`run_capped`] / [`collect_capped`] drain stdout and stderr
//!   concurrently into head+tail buffers capped **during** reading:
//!   memory stays bounded no matter how much a child prints (the old
//!   `wait_with_output` pattern buffered everything in RAM first and
//!   capped afterwards). On timeout the whole tree is killed and the
//!   partial head+tail capture is returned with `timed_out = true`.

use primecortex_types::{PrimeCortexError, Result};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::process::Child;

/// Default per-stream byte cap for [`run_capped`] (1 MiB retained as
/// head+tail; the rest is counted and discarded while draining).
pub const DEFAULT_MAX_BYTES_PER_STREAM: usize = 1024 * 1024;
/// Grace for pipe readers to reach EOF after the child exits or is
/// killed before the handles are aborted (detached grandchildren can
/// hold a pipe open; we kill the group once and then stop waiting).
const READ_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Configuration for [`run_capped`] / [`collect_capped`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapConfig {
    /// Wall-clock timeout; on expiry the tree is killed.
    pub timeout: Duration,
    /// Bytes retained per stream (head+tail), enforced while reading.
    pub max_bytes_per_stream: usize,
}

impl CapConfig {
    /// Timeout with the default per-stream cap.
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            max_bytes_per_stream: DEFAULT_MAX_BYTES_PER_STREAM,
        }
    }

    /// Timeout with an explicit per-stream byte cap.
    #[must_use]
    pub const fn with_max_bytes(timeout: Duration, max_bytes_per_stream: usize) -> Self {
        Self {
            timeout,
            max_bytes_per_stream,
        }
    }
}

/// Failure of [`run_capped`] / [`collect_capped`], split so callers can
/// keep their historical spawn-vs-run error messages.
#[derive(Debug)]
pub enum ProcError {
    /// Spawning the child failed (binary missing, fork failure, ...).
    Spawn(std::io::Error),
    /// Waiting for the spawned child failed.
    Wait(std::io::Error),
}

impl std::fmt::Display for ProcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcError::Spawn(e) => write!(f, "spawn failed: {e}"),
            ProcError::Wait(e) => write!(f, "wait failed: {e}"),
        }
    }
}

impl std::error::Error for ProcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProcError::Spawn(e) | ProcError::Wait(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for ProcError {
    fn from(e: std::io::Error) -> Self {
        ProcError::Wait(e)
    }
}

/// Output of one capped run: retained head+tail bytes per stream plus
/// the exit status and exact byte totals seen (retained + discarded).
#[derive(Debug)]
pub struct CappedOutput {
    /// Exit status of the child (`code()` is `None` when signalled,
    /// including after a timeout kill).
    pub status: ExitStatus,
    /// Retained stdout bytes (head+tail when truncated).
    pub stdout: Vec<u8>,
    /// Retained stderr bytes (head+tail when truncated).
    pub stderr: Vec<u8>,
    /// Whether the run hit `CapConfig::timeout` and was killed.
    pub timed_out: bool,
    /// Whether stdout exceeded the cap (middle bytes discarded).
    pub stdout_truncated: bool,
    /// Whether stderr exceeded the cap (middle bytes discarded).
    pub stderr_truncated: bool,
    /// Total stdout bytes the child produced (retained + discarded).
    pub stdout_total_bytes: u64,
    /// Total stderr bytes the child produced (retained + discarded).
    pub stderr_total_bytes: u64,
}

impl CappedOutput {
    /// Whether either stream was truncated by the cap.
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.stdout_truncated || self.stderr_truncated
    }

    /// Numeric exit code (`None` when signalled / timed out).
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }

    /// Whether the child exited successfully.
    #[must_use]
    pub fn success(&self) -> bool {
        self.status.success()
    }
}

/// Bounded head+tail byte buffer: keeps the first half of the cap and
/// a rolling tail of the second half; everything else is counted and
/// dropped. Memory never exceeds the cap.
#[derive(Debug)]
pub(crate) struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_limit: usize,
    tail_limit: usize,
    total: u64,
}

impl HeadTailBuffer {
    /// Empty buffer retaining at most `cap` bytes in total.
    pub(crate) fn new(cap: usize) -> Self {
        let head_limit = cap.div_ceil(2);
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            head_limit,
            tail_limit: cap - head_limit,
            total: 0,
        }
    }

    /// Feed one read chunk; retained memory stays within the cap.
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let mut rest = chunk;
        if self.head.len() < self.head_limit {
            let take = (self.head_limit - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        if !rest.is_empty() && self.tail_limit > 0 {
            self.tail.extend(rest.iter().copied());
            while self.tail.len() > self.tail_limit {
                self.tail.pop_front();
            }
        }
    }

    /// Assemble retained bytes and report total + truncation.
    pub(crate) fn finish(self) -> (Vec<u8>, bool, u64) {
        let retained = self.head.len() + self.tail.len();
        let truncated = (self.total as usize) > retained;
        let mut out = self.head;
        out.extend(self.tail.iter().copied());
        (out, truncated, self.total)
    }
}
/// Whether `pid` is safe to signal: only real child pids, never 0
/// (own group), 1 (init) or negative (broadcast masks).
#[must_use]
pub const fn pid_is_killable(pid: i32) -> bool {
    pid > 1
}

/// Signal a whole process group (Unix: `kill(-pid, sig)` then the
/// leader; Windows: `taskkill /T /PID`, forced when `sig == 9`).
/// No-op for unkillable pids (see [`pid_is_killable`]).
pub fn signal_process_group(pid: i32, sig: i32) {
    if !pid_is_killable(pid) {
        return;
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: FFI kill with constant signal numbers; ESRCH (group
        // already gone) is tolerated by ignoring the return values.
        unsafe {
            let _ = kill(-pid, sig);
            let _ = kill(pid, sig);
        }
    }
    #[cfg(windows)]
    {
        windows_taskkill(pid, sig == 9);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = sig;
    }
}

/// SIGKILL the whole process tree rooted at `pid` (group on Unix,
/// `taskkill /T /F /PID` on Windows). No-op for unkillable pids.
pub fn kill_tree(pid: i32) {
    signal_process_group(pid, 9);
}

/// Whether process group `pgid` still has a surviving member other
/// than its leader (TOOLS-17). Linux-only via `/proc/<pid>/stat`
/// (field 5 is the pgrp; the comm field may contain spaces or
/// parens, so parse after the last `)`). After the leader was
/// reaped, its pid can be recycled as an unrelated group leader —
/// such a recycled leader is exactly the `pid == pgid` entry this
/// check excludes, so a positive answer proves the group is still
/// the detached-grandchild group we spawned. Conservative `false`
/// everywhere else (no second signal).
#[cfg(target_os = "linux")]
fn group_has_surviving_member(pgid: i32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == pgid {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        // SAFETY-UTF8: `close + 1` crosses the ASCII `)` found by `rfind`.
        #[allow(clippy::string_slice)]
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        if fields.next().and_then(|pgrp| pgrp.parse::<i32>().ok()) == Some(pgid) {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn group_has_surviving_member(_pgid: i32) -> bool {
    false
}

#[cfg(windows)]
fn windows_taskkill(pid: i32, force: bool) {
    let mut cmd = std::process::Command::new("taskkill");
    cmd.arg("/PID")
        .arg(pid.to_string())
        .arg("/T")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if force {
        cmd.arg("/F");
    }
    let _ = cmd.status();
}

/// `setpgid(0, 0)` for the calling (child) process: makes it a
/// process-group leader so group signals reach its children.
/// Returns the raw syscall result (0 on success). Unix only;
/// elsewhere a no-op returning 0.
#[cfg(unix)]
pub fn setpgid_self() -> i32 {
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    // SAFETY: plain FFI call with constant args; no Rust state touched.
    unsafe { setpgid(0, 0) }
}

/// Non-Unix stub for [`setpgid_self`] (always success).
#[cfg(not(unix))]
pub fn setpgid_self() -> i32 {
    0
}

/// Put a `tokio` child in its own process group via `pre_exec`
/// (Unix). Callers with their own `pre_exec` (e.g. rlimits) should
/// call [`setpgid_self`] inside that closure instead — `pre_exec`
/// installs a single closure.
pub fn configure_process_group(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY (process-group): `pre_exec` only calls `setpgid`,
        // which is async-signal-safe; no Rust object state is touched.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                if setpgid_self() != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// [`configure_process_group`] for a blocking `std` child (REPLs).
pub fn configure_process_group_std(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY (process-group): `pre_exec` only calls `setpgid`,
        // which is async-signal-safe; no Rust object state is touched.
        unsafe {
            cmd.pre_exec(|| {
                if setpgid_self() != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Spawn a `tokio` child in its own process group (see
/// [`configure_process_group`]). Use when the caller must interact
/// with the child (e.g. write stdin) before [`collect_capped`].
pub fn spawn_grouped(cmd: &mut tokio::process::Command) -> std::io::Result<Child> {
    configure_process_group(cmd);
    spawn_busy_retry(cmd)
}

/// Spawn, retrying `ETXTBSY` ("text file busy") a few times. A script this
/// process just wrote can stay open for writing for a moment in a child
/// that another thread forked between `fork` and `exec`; a short pause and
/// a retry is the standard remedy. This is a rare error path, so the tiny
/// blocking sleep (at most 150 ms in total) is acceptable.
fn spawn_busy_retry(cmd: &mut tokio::process::Command) -> std::io::Result<Child> {
    let mut attempt: u64 = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 5 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
            other => return other,
        }
    }
}

/// Kills the child's process tree when dropped (cancel path), unless
/// disarmed after the child was reaped. The `pid > 1` guard in
/// [`kill_tree`] keeps a missing pid from ever signalling init.
#[derive(Debug)]
pub struct ProcessGroupGuard(Option<i32>);

impl ProcessGroupGuard {
    /// Guard for `pid` (the child's pid, which is also its group id
    /// when spawned via [`configure_process_group`]).
    #[must_use]
    pub const fn new(pid: Option<i32>) -> Self {
        Self(pid)
    }

    /// The guarded pid, if any.
    #[must_use]
    pub const fn pid(&self) -> Option<i32> {
        self.0
    }

    /// Disarm after the child exited and was reaped, so the drop can
    /// never signal a recycled pid.
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_tree(pid);
        }
    }
}

/// Create a fresh private temp directory `"{prefix}-{pid}-{nanos}-{seq}"`
/// with mode `0700` (Unix). Unique per call and retrying on collision
/// instead of trusting a predictable pre-created path (a co-tenant
/// planting a symlink at the predictable name gets `AlreadyExists`
/// and we move on to a fresh name).
pub fn create_private_temp_dir(prefix: &str) -> std::io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        #[cfg(unix)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "create_private_temp_dir: exhausted unique names",
        )
    }))
}

/// Map an `io` error to the crate error type (spawn-context message
/// supplied by the caller).
pub(crate) fn proc_error_to_tool(context: &str, e: &ProcError) -> PrimeCortexError {
    match e {
        ProcError::Spawn(inner) => {
            if inner.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::Unsupported(format!("{context}: executable not found: {inner}"))
            } else {
                PrimeCortexError::Tool(format!("{context}: spawn failed: {inner}"))
            }
        }
        ProcError::Wait(inner) => PrimeCortexError::Tool(format!("{context} failed: {inner}")),
    }
}

/// Drain one piped stream into a [`HeadTailBuffer`] until EOF. The
/// pipe is always drained to EOF (even past the cap) so the child
/// never blocks on a full pipe.
async fn pump<R>(mut reader: R, cap: usize) -> HeadTailBuffer
where
    R: AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt as _;
    let mut buf = HeadTailBuffer::new(cap);
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.push(&chunk[..n]),
        }
    }
    buf
}

async fn drain_handle(
    handle: Option<tokio::task::JoinHandle<HeadTailBuffer>>,
    cap: usize,
    pid: Option<i32>,
) -> HeadTailBuffer {
    let Some(mut handle) = handle else {
        return HeadTailBuffer::new(cap);
    };
    if let Ok(Ok(buf)) = tokio::time::timeout(READ_DRAIN_GRACE, &mut handle).await {
        return buf;
    }
    // A pipe may still be held by a detached grandchild: kill the
    // group once more, give the reader a second grace window, then
    // abort the handle rather than hang forever. The reaped leader's
    // pid may already have been recycled as an unrelated process-
    // group leader (TOOLS-17), so the second signal fires only when
    // a surviving non-leader member proves the group is still ours.
    if let Some(pid) = pid
        && group_has_surviving_member(pid)
    {
        kill_tree(pid);
    }
    if let Ok(Ok(buf)) = tokio::time::timeout(READ_DRAIN_GRACE, &mut handle).await {
        return buf;
    }
    handle.abort();
    HeadTailBuffer::new(cap)
}
/// Collect an already-spawned child's piped stdout/stderr into
/// capped head+tail buffers, waiting with `config.timeout`; on
/// timeout the whole tree is killed and the partial capture is
/// returned (`timed_out = true`). If the awaiting future is dropped
/// (cancel), the internal [`ProcessGroupGuard`] kills the tree and
/// the child's own `kill_on_drop` (when the caller set it) kills the
/// leader — no orphan grandchildren survive.
pub async fn collect_capped(
    mut child: Child,
    config: CapConfig,
) -> std::result::Result<CappedOutput, ProcError> {
    let cap = config.max_bytes_per_stream;
    let pid: Option<i32> = child.id().map(|v| v as i32);
    let mut guard = ProcessGroupGuard::new(pid);
    let stdout_handle = child
        .stdout
        .take()
        .map(|reader| tokio::spawn(pump(reader, cap)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|reader| tokio::spawn(pump(reader, cap)));

    let (status, timed_out) = match tokio::time::timeout(config.timeout, child.wait()).await {
        Ok(Ok(status)) => (status, false),
        Ok(Err(e)) => return Err(ProcError::Wait(e)),
        Err(_elapsed) => {
            if let Some(pid) = pid {
                kill_tree(pid);
            }
            // Reap after the group kill; SIGKILL cannot be ignored.
            let status = child.wait().await.map_err(ProcError::Wait)?;
            (status, true)
        }
    };
    // Child exited and was reaped: disarm so the drop guard can
    // never signal a recycled pid.
    guard.disarm();

    let (stdout_buf, stderr_buf) = tokio::join!(
        drain_handle(stdout_handle, cap, pid),
        drain_handle(stderr_handle, cap, pid)
    );
    let (stdout, stdout_truncated, stdout_total) = stdout_buf.finish();
    let (stderr, stderr_truncated, stderr_total) = stderr_buf.finish();
    Ok(CappedOutput {
        status,
        stdout,
        stderr,
        timed_out,
        stdout_truncated,
        stderr_truncated,
        stdout_total_bytes: stdout_total,
        stderr_total_bytes: stderr_total,
    })
}

/// Spawn `command` in its own process group and collect its output
/// with [`collect_capped`] semantics. The caller configures argv,
/// cwd, env and stdio; stdout/stderr must be piped to be captured.
/// Callers needing a custom `pre_exec` (e.g. rlimits) should spawn
/// themselves (calling [`setpgid_self`] in the closure) and pass the
/// child to [`collect_capped`] instead.
pub async fn run_capped(
    mut command: tokio::process::Command,
    config: CapConfig,
) -> std::result::Result<CappedOutput, ProcError> {
    configure_process_group(&mut command);
    let child = spawn_busy_retry(&mut command).map_err(ProcError::Spawn)?;
    collect_capped(child, config).await
}

/// `create_private_temp_dir` mapped to the crate error type.
pub fn create_private_temp_dir_mapped(prefix: &str, context: &str) -> Result<PathBuf> {
    create_private_temp_dir(prefix)
        .map_err(|e| PrimeCortexError::Tool(format!("{context}: create workdir: {e}")))
}

#[cfg(all(unix, target_os = "linux"))]
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn group_member_check_survives_leader_reap() {
        // Leader spawns a detached grandchild in its own group,
        // then exits; the check must still see the group (so the
        // drain path may signal it) and stop seeing it once the
        // grandchild is gone (TOOLS-17).
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 30 &")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_grouped(&mut cmd).expect("spawn grouped sh");
        let pid = i32::try_from(child.id().expect("child pid")).expect("pid fits");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            group_has_surviving_member(pid),
            "grandchild sleep must register as a surviving group member"
        );
        let _ = child.kill().await;
        let _ = child.wait().await;
        assert!(
            group_has_surviving_member(pid),
            "member check must hold after the leader is reaped"
        );
        kill_tree(pid);
        let mut gone = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !group_has_surviving_member(pid) {
                gone = true;
                break;
            }
        }
        assert!(gone, "group must be gone after kill_tree cleanup");
    }
}
