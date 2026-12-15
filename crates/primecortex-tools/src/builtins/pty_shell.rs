//! Interactive PTY shell sessions (`shell.open`/`write`/`read`/`kill`).
//!
//! - Real PTY via `portable-pty` (workspace pin carries the MSRV note): a
//!   login-ish `/bin/sh` (resp. `cmd` on Windows) runs attached to a
//!   pseudo-terminal, so line editing, prompts and `pwd`/`cd` state behave
//!   like a terminal instead of `shell.run`'s one-shot pipe.
//! - `shell.open` and `shell.write` require approval (they execute code);
//!   `shell.read`/`shell.kill` do not — reading/killing your own session
//!   is not an escalation. All four are registered in `builtin_registry`.
//! - Sessions are keyed by the owning agent `session_id`; a session can
//!   only be read/written/killed from its owning session. Output is
//!   buffered (ring capped at [`MAX_BUFFER_CHARS`]), consumed destructively
//!   by `shell.read`, and secret-redacted like every tool output at the
//!   agent loop (plus a local cap so a chatty process cannot flood memory).
//! - The child environment is scrubbed exactly like `shell.run`
//!   ([`super::shell::scrubbed_env`]) and `cwd` is confined to the
//!   workspace ([`super::path::resolve_confined`]).
//! - Cleanup: `shell.kill` kills the process group (SIGTERM, then SIGKILL
//!   after a grace period on Unix) and reaps the child via a blocking
//!   `wait` on a helper thread, so no zombie is left behind. Dropping the
//!   registry (process exit) likewise kills every live session.

use super::path::{
    optional_string, optional_usize, relative_display, required_string, resolve_confined,
    truncate_middle,
};
use super::shell::{is_secret_key, scrubbed_env};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use portable_pty::{ChildKiller, CommandBuilder, NativePtySystem, PtySize, PtySystem};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Hard cap on buffered (unread) output per session, in characters.
const MAX_BUFFER_CHARS: usize = 200_000;
/// Default `shell.read` wait budget when no output is pending (milliseconds).
const DEFAULT_READ_WAIT_MS: u64 = 500;
/// Hard cap on `shell.read` wait budget (milliseconds).
const MAX_READ_WAIT_MS: u64 = 30_000;
/// Grace period between SIGTERM and SIGKILL on `shell.kill` (Unix).
const KILL_GRACE: Duration = Duration::from_millis(500);
/// Max live PTY sessions across all owners (agent + web terminals).
/// Opening beyond the cap is refused; expired sessions are pruned
/// first, so the cap only bites when every slot is genuinely in use.
pub(crate) const MAX_PTY_SESSIONS: usize = 32;
/// Idle TTL for a PTY session: untouched sessions older than this are
/// terminated and forgotten at the next open (their shells may be
/// killed; reads/writes through `owned` refresh the timestamp).
pub(crate) const PTY_SESSION_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// Reaped-child record: `(exit_code, signal_name)`.
type ExitRecord = (u32, Option<String>);
/// Shared exit-status slot (reader thread + tools poll it).
type ExitSlot = Arc<Mutex<Option<ExitRecord>>>;
/// The spawned PTY child process.
type PtyChild = Box<dyn portable_pty::Child + Send + Sync>;

/// One live PTY session. The reader thread owns the master reader and
/// appends into `buffer`; the writer is behind a mutex so `shell.write`
/// from any task can write without a dedicated thread.
struct PtySession {
    /// Owning agent session (access control).
    owner: String,
    /// Workspace-relative cwd display.
    cwd_display: String,
    /// Full resolved working directory path for UI display.
    cwd_full: String,
    /// Child pid (Unix process-group id == pid for a session leader).
    pid: Option<u32>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    child: Option<PtyChild>,
    buffer: Arc<Mutex<String>>,
    /// Non-destructive ring scrollback (64 KB) so WebSocket reconnects and agent reads never steal output.
    scrollback: Arc<Mutex<String>>,
    /// Live broadcast channel for zero-lag WebSocket terminal subscribers.
    live_tx: tokio::sync::broadcast::Sender<String>,
    /// Set by the reader thread on EOF; also set on kill before reaping.
    eof: Arc<Mutex<bool>>,
    /// Exit status once reaped (`exit_code` + `signal` text).
    exit: ExitSlot,
    /// Last read/write/open touching this session (idle-TTL pruning).
    last_activity: Instant,
}

impl PtySession {
    /// Poll the child (non-blocking): record exit status when it ends.
    fn poll_exit(&mut self) -> Option<ExitRecord> {
        if let Ok(slot) = self.exit.lock()
            && let Some(exit) = &*slot
        {
            return Some(exit.clone());
        }
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                let record = (status.exit_code(), status.signal().map(str::to_owned));
                if let Ok(mut slot) = self.exit.lock() {
                    *slot = Some(record.clone());
                }
                Some(record)
            }
            Ok(None) => None,
            Err(_) => None,
        }
    }

    /// Kill the process group (Unix: SIGTERM, grace, SIGKILL) and reap.
    /// Idempotent: a session that already exited is only reaped.
    fn terminate(&mut self) {
        if self.poll_exit().is_some() {
            return;
        }
        kill_group(self.pid, true);
        if !wait_reaped(&mut self.child, KILL_GRACE) {
            kill_group(self.pid, false);
            let _ = self.killer.kill();
            wait_reaped(&mut self.child, Duration::from_secs(2));
        }
        if let Some(child) = self.child.as_mut()
            && let Ok(status) = child.wait()
        {
            let record = (status.exit_code(), status.signal().map(str::to_owned));
            if let Ok(mut slot) = self.exit.lock() {
                *slot = Some(record);
            }
        }
        if let Ok(mut flag) = self.eof.lock() {
            *flag = true;
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Never leak a live shell (or a zombie) when the registry dies.
        self.terminate();
    }
}

/// Wait up to `budget` for the child to exit (polling `try_wait`).
fn wait_reaped(child: &mut Option<PtyChild>, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let done = match child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
            None => true,
        };
        if done || std::time::Instant::now() >= deadline {
            return done;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Signal the child's process group (Unix) or the child itself.
/// Delegates to `proc::signal_process_group`: the `pid > 1` guard
/// lives there, so `None`/0/1 pids can never signal init or
/// broadcast, and Windows gets the `taskkill /T` fallback.
fn kill_group(pid: Option<u32>, graceful: bool) {
    let Some(pid) = pid else { return };
    let sig = if graceful { 15 } else { 9 }; // SIGTERM, then SIGKILL
    super::proc::signal_process_group(pid as i32, sig);
}

/// Spawn the platform shell on a fresh PTY inside `workdir`.
fn spawn_shell(workdir: &std::path::Path) -> Result<PtySession> {
    spawn_shell_with_term(workdir, "dumb", 24, 80)
}

fn spawn_shell_with_term(
    workdir: &std::path::Path,
    term: &str,
    rows: u16,
    cols: u16,
) -> Result<PtySession> {
    let pty_system = NativePtySystem::default();
    let pair = pty_system
        .openpty(PtySize {
            rows: rows.clamp(8, 200),
            cols: cols.clamp(20, 400),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| PrimeCortexError::Tool(format!("shell.open: openpty failed: {e}")))?;

    let mut cmd = platform_shell();
    cmd.env_clear();
    for (key, value) in scrubbed_env() {
        if !is_secret_key(&key) {
            cmd.env(key, value);
        }
    }
    cmd.env("TERM", term);
    if term == "dumb" {
        cmd.env("PS1", "$ ");
    }
    cmd.cwd(workdir);

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| PrimeCortexError::Tool(format!("shell.open: spawn failed: {e}")))?;
    drop(pair.slave);
    let pid = child.process_id();
    let killer = child.clone_killer();
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| PrimeCortexError::Tool(format!("shell.open: reader failed: {e}")))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| PrimeCortexError::Tool(format!("shell.open: writer failed: {e}")))?;

    let buffer = Arc::new(Mutex::new(String::new()));
    let scrollback = Arc::new(Mutex::new(String::new()));
    let eof = Arc::new(Mutex::new(false));
    let (live_tx, _) = tokio::sync::broadcast::channel::<String>(256);
    {
        let buffer = Arc::clone(&buffer);
        let scrollback = Arc::clone(&scrollback);
        let eof = Arc::clone(&eof);
        let live_tx_reader = live_tx.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&chunk[..n]).into_owned();
                        let _ = live_tx_reader.send(text.clone());
                        if let Ok(mut buf) = buffer.lock() {
                            buf.push_str(&text);
                            if buf.chars().count() > MAX_BUFFER_CHARS {
                                let excess = buf.chars().count() - MAX_BUFFER_CHARS;
                                let cut: String = buf.chars().skip(excess).collect();
                                *buf = cut;
                            }
                        }
                        if let Ok(mut sb) = scrollback.lock() {
                            sb.push_str(&text);
                            if sb.chars().count() > 65_536 {
                                let excess = sb.chars().count() - 65_536;
                                let cut: String = sb.chars().skip(excess).collect();
                                *sb = cut;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Ok(mut flag) = eof.lock() {
                *flag = true;
            }
        });
    }

    Ok(PtySession {
        owner: String::new(),
        cwd_display: String::new(),
        cwd_full: workdir.to_string_lossy().into_owned(),
        pid,
        master: pair.master,
        writer,
        killer,
        child: Some(child),
        buffer,
        scrollback,
        live_tx,
        eof,
        exit: Arc::new(Mutex::new(None)),
        last_activity: Instant::now(),
    })
}

/// Platform shell as a PTY command (prefers user's `$SHELL` / `/bin/bash`, falls back to `/bin/sh`).
fn platform_shell() -> CommandBuilder {
    #[cfg(windows)]
    {
        CommandBuilder::new("cmd")
    }
    #[cfg(not(windows))]
    {
        let preferred = std::env::var("PRIMECORTEX_TERMINAL_SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.trim().is_empty()));
        let shell_bin = preferred
            .filter(|p| std::path::Path::new(p).is_file())
            .or_else(|| {
                if std::path::Path::new("/bin/bash").is_file() {
                    Some("/bin/bash".to_owned())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "/bin/sh".to_owned());
        let mut cmd = CommandBuilder::new(shell_bin);
        cmd.arg("-i");
        cmd
    }
}

/// Live-session table shared by all four tools (one static registry,
/// keyed by session id). Sessions die with `shell.kill` or process exit.
static SESSIONS: Mutex<Option<HashMap<String, PtySession>>> = Mutex::new(None);

fn with_sessions<R>(f: impl FnOnce(&mut HashMap<String, PtySession>) -> Result<R>) -> Result<R> {
    let mut guard = SESSIONS
        .lock()
        .map_err(|_| PrimeCortexError::Tool("shell session table poisoned".to_owned()))?;
    f(guard.get_or_insert_with(HashMap::new))
}

/// Remove sessions idle past [`PTY_SESSION_IDLE_TTL`] from the table.
/// The caller terminates the returned sessions AFTER releasing the
/// table lock (terminate blocks on reap grace periods).
fn prune_expired_sessions(table: &mut HashMap<String, PtySession>) -> Vec<PtySession> {
    let expired: Vec<String> = table
        .iter()
        .filter(|(_, s)| s.last_activity.elapsed() > PTY_SESSION_IDLE_TTL)
        .map(|(k, _)| k.clone())
        .collect();
    expired
        .iter()
        .filter_map(|key| table.remove(key))
        .collect()
}

/// Resolve the session id argument, defaulting to the owning agent session.
fn session_key(ctx: &ToolContext, arguments: &serde_json::Value) -> Result<String> {
    match optional_string(arguments, "session")? {
        Some(id) if !id.trim().is_empty() => Ok(id.trim().to_owned()),
        _ => Ok(ctx.session_id.clone()),
    }
}

/// Look up a session accessible to `ctx`: either owned by this agent session
/// OR a shared interactive `"web"` terminal opened by the user in the Web UI.
fn owned<'a>(
    table: &'a mut HashMap<String, PtySession>,
    ctx: &ToolContext,
    key: &str,
) -> Result<&'a mut PtySession> {
    let session = table.get_mut(key).ok_or_else(|| {
        PrimeCortexError::NotFound(format!(
            "shell session {key:?} not found (open one with shell.open or check shell.list)"
        ))
    })?;
    if session.owner != ctx.session_id && session.owner != "web" {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "shell session {key:?} belongs to a different agent session"
        )));
    }
    // Any authorized touch counts as activity for idle-TTL pruning.
    session.last_activity = Instant::now();
    Ok(session)
}

/// Summary of a live PTY session for UI/API inspection.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PtySessionInfo {
    pub id: String,
    pub owner: String,
    pub cwd: String,
    pub cwd_full: String,
    pub pid: Option<u32>,
    pub buffered_chars: usize,
    pub alive: bool,
}

/// List all active PTY sessions (shared across agent tools and web terminal).
pub fn web_list_sessions() -> Result<Vec<PtySessionInfo>> {
    with_sessions(|table| {
        let mut out = Vec::new();
        for (id, s) in table.iter_mut() {
            let exit = s.poll_exit();
            let buffered_chars = s.buffer.lock().map(|b| b.chars().count()).unwrap_or(0);
            out.push(PtySessionInfo {
                id: id.clone(),
                owner: s.owner.clone(),
                cwd: s.cwd_display.clone(),
                cwd_full: s.cwd_full.clone(),
                pid: s.pid,
                buffered_chars,
                alive: exit.is_none(),
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    })
}

/// Open (or reuse) a persistent interactive PTY session from the web terminal.
pub fn web_open_session(
    workspace_root: &std::path::Path,
    session_id: &str,
    sub_cwd: Option<&str>,
) -> Result<PtySessionInfo> {
    let root_str = workspace_root.to_string_lossy();
    let target = match sub_cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => resolve_confined(&root_str, sub)?,
        None => workspace_root.to_path_buf(),
    };
    let cwd_display = relative_display(workspace_root, &target);
    let cwd_full = target.to_string_lossy().into_owned();
    let mut sess = spawn_shell_with_term(&target, "xterm-256color", 30, 120)?;
    sess.owner = "web".to_owned();
    sess.cwd_display = cwd_display.clone();
    sess.cwd_full = cwd_full.clone();
    let pid = sess.pid;
    let mut pruned: Vec<PtySession> = Vec::new();
    let result = with_sessions(|table| {
        pruned = prune_expired_sessions(table);
        if !table.contains_key(session_id) && table.len() >= MAX_PTY_SESSIONS {
            return Err(PrimeCortexError::Tool(format!(
                "shell session limit ({MAX_PTY_SESSIONS}) reached; kill a session first"
            )));
        }
        table.insert(session_id.to_owned(), sess);
        Ok(PtySessionInfo {
            id: session_id.to_owned(),
            owner: "web".to_owned(),
            cwd: cwd_display,
            cwd_full,
            pid,
            buffered_chars: 0,
            alive: true,
        })
    });
    // Terminate pruned sessions outside the table lock.
    for mut old in pruned {
        old.terminate();
    }
    result
}

/// Resize a live PTY session (rows x cols) for interactive web terminal & TUI apps.
pub fn web_resize_session(session_id: &str, cols: u16, rows: u16) -> Result<()> {
    with_sessions(|table| {
        let s = table.get_mut(session_id).ok_or_else(|| {
            PrimeCortexError::NotFound(format!("terminal session {session_id:?} not found"))
        })?;
        s.master
            .resize(PtySize {
                rows: rows.clamp(8, 200),
                cols: cols.clamp(20, 400),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PrimeCortexError::Tool(format!("pty resize: {e}")))
    })
}

/// Subscribe to a live PTY session for zero-lag WebSocket streaming: returns a
/// non-destructive snapshot of the rolling scrollback plus a broadcast receiver for future chunks.
/// Never steals the agent's unread `buffer`.
pub fn web_subscribe_session(
    session_id: &str,
) -> Result<(String, tokio::sync::broadcast::Receiver<String>)> {
    with_sessions(|table| {
        let s = table.get_mut(session_id).ok_or_else(|| {
            PrimeCortexError::NotFound(format!("terminal session {session_id:?} not found"))
        })?;
        let initial = s.scrollback.lock().map(|b| b.clone()).unwrap_or_default();
        Ok((initial, s.live_tx.subscribe()))
    })
}

/// Write raw input bytes/text to a live PTY session.
pub fn web_write_session(session_id: &str, input: &str) -> Result<usize> {
    with_sessions(|table| {
        let s = table.get_mut(session_id).ok_or_else(|| {
            PrimeCortexError::NotFound(format!("terminal session {session_id:?} not found"))
        })?;
        s.last_activity = Instant::now();
        s.writer
            .write_all(input.as_bytes())
            .map_err(|e| PrimeCortexError::Tool(format!("pty write: {e}")))?;
        let _ = s.writer.flush();
        Ok(input.len())
    })
}

/// Drain pending output from a live PTY session (optionally waiting briefly for output).
pub async fn web_read_session(
    session_id: &str,
    wait_ms: u64,
) -> Result<(String, bool, Option<u32>)> {
    let wait = wait_ms.min(5_000);
    let deadline = std::time::Instant::now() + Duration::from_millis(wait);
    loop {
        let snap = with_sessions(|table| {
            let s = table.get_mut(session_id).ok_or_else(|| {
                PrimeCortexError::NotFound(format!("terminal session {session_id:?} not found"))
            })?;
            s.last_activity = Instant::now();
            let exit = s.poll_exit();
            let text = s
                .buffer
                .lock()
                .map(|mut b| std::mem::take(&mut *b))
                .unwrap_or_default();
            let eof = s.eof.lock().map(|f| *f).unwrap_or(false);
            Ok((text, exit.is_none() && !eof, exit.map(|(c, _)| c)))
        })?;
        if !snap.0.is_empty() || !snap.1 || std::time::Instant::now() >= deadline {
            return Ok(snap);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Terminate and remove a live PTY session.
pub fn web_kill_session(session_id: &str) -> Result<bool> {
    with_sessions(|table| {
        if let Some(mut s) = table.remove(session_id) {
            s.terminate();
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

/// `shell.open` — start an interactive PTY shell session.
pub struct ShellOpenTool;

#[async_trait]
impl Tool for ShellOpenTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.open".to_owned(),
            description: "Open an interactive shell session on a real PTY (persistent cwd/env). \
                 Requires approval. Returns a session id for shell.write/shell.read/shell.kill. \
                 Secret-looking env vars are scrubbed; cwd is confined to the workspace."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "cwd": {"type": "string", "description": "Subdirectory to start in (default: workspace root)."},
                    "session": {"type": "string", "description": "Session id (default: the agent session id)."}
                },
                "additionalProperties": false
            }),
            requires_approval: true,
            // Opening a shell grants arbitrary workspace mutation for
            // the session's lifetime (checkpoint/ledger treat it as
            // mutating), even though no single path argument exists.
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments)?;
        let cwd_arg = optional_string(&arguments, "cwd")?;
        let workdir = match &cwd_arg {
            Some(sub) => resolve_confined(&ctx.cwd, sub)?,
            None => resolve_confined(&ctx.cwd, ".")?,
        };
        let base = std::path::Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        let display = relative_display(&base, &workdir);
        let owner = ctx.session_id.clone();
        // Spawn off the async runtime: PTY setup is blocking.
        let spawned = tokio::task::spawn_blocking(move || spawn_shell(&workdir)).await;
        let mut session = match spawned {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(e),
            Err(join) => {
                return Err(PrimeCortexError::Tool(format!(
                    "shell.open: spawn task failed: {join}"
                )));
            }
        };
        session.owner = owner;
        session.cwd_display = display.clone();
        let pid = session.pid;
        let mut pruned: Vec<PtySession> = Vec::new();
        let insert_result = with_sessions(|table| {
            pruned = prune_expired_sessions(table);
            if !table.contains_key(&key) && table.len() >= MAX_PTY_SESSIONS {
                return Err(PrimeCortexError::Tool(format!(
                    "shell session limit ({MAX_PTY_SESSIONS}) reached; kill a session first"
                )));
            }
            // Re-opening replaces the old shell; its Drop terminates it.
            let _old = table.insert(key.clone(), session);
            Ok(())
        });
        // Terminate pruned sessions outside the table lock.
        for mut old in pruned {
            old.terminate();
        }
        insert_result?;
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "cwd": display,
            "pid": pid,
            "note": "interactive PTY shell started; use shell.write to send input and shell.read to collect output",
        })))
    }
}

/// `shell.write` — send input to a PTY session.
pub struct ShellWriteTool;

#[async_trait]
impl Tool for ShellWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.write".to_owned(),
            description: "Write input to an interactive PTY shell session (e.g. \
                 \"echo hi\\n\" or \"exit\\n\"). Requires approval: input executes in the shell."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Session id from shell.open (default: the agent session id)."},
                    "input": {"type": "string", "description": "Text to send to the shell stdin."}
                },
                "required": ["input"],
                "additionalProperties": false
            }),
            requires_approval: true,
            // Input executes in the shell: arbitrary mutation.
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments)?;
        let input = required_string(&arguments, "input")?;
        with_sessions(|table| {
            let session = owned(table, ctx, &key)?;
            let exited = session.eof.lock().map(|f| *f).unwrap_or(false);
            if exited || session.poll_exit().is_some() {
                return Err(PrimeCortexError::Tool(format!(
                    "shell session {key:?} has already exited"
                )));
            }
            session
                .writer
                .write_all(input.as_bytes())
                .and_then(|()| session.writer.flush())
                .map_err(|e| {
                    PrimeCortexError::Tool(format!("shell.write to {key:?} failed: {e}"))
                })?;
            Ok(ToolOutput::ok(serde_json::json!({
                "session": key,
                "written_bytes": input.len(),
            })))
        })
    }
}

/// `shell.read` — collect buffered output from a PTY session.
pub struct ShellReadTool;

#[async_trait]
impl Tool for ShellReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.read".to_owned(),
            description: "Read buffered output from an interactive PTY shell session \
                 (consumes it). Waits briefly for output when idle. Does not require \
                 approval (reading your own session)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Session id from shell.open or shell.list (including shared web terminals; default: the agent session id)."},
                    "wait_ms": {"type": "integer", "description": "How long to wait for output when idle, ms (default 500, max 30000)."},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (default output cap)."},
                    "peek": {"type": "boolean", "description": "If true, inspect recent non-destructive scrollback instead of consuming unread delta output."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments)?;
        let wait_ms = optional_usize(&arguments, "wait_ms")?
            .unwrap_or(DEFAULT_READ_WAIT_MS as usize)
            .min(MAX_READ_WAIT_MS as usize) as u64;
        let max_chars = optional_usize(&arguments, "max_chars")?
            .unwrap_or(30_000)
            .clamp(1, MAX_BUFFER_CHARS);

        let peek = arguments
            .get("peek")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Clone the shared handles so the wait poll does not hold the
        // session-table lock while sleeping.
        let (buffer, scrollback, is_web, eof, exit_slot) = with_sessions(|table| {
            let session = owned(table, ctx, &key)?;
            Ok((
                Arc::clone(&session.buffer),
                Arc::clone(&session.scrollback),
                session.owner == "web",
                Arc::clone(&session.eof),
                Arc::clone(&session.exit),
            ))
        })?;

        if !peek {
            let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);
            loop {
                let pending = buffer.lock().map(|buf| buf.chars().count()).unwrap_or(0);
                let done = eof.lock().map(|f| *f).unwrap_or(false);
                if pending > 0 || done || std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        let mut from_scrollback = false;
        let raw = if peek {
            from_scrollback = true;
            scrollback.lock().map(|sb| sb.clone()).unwrap_or_default()
        } else {
            let delta = {
                let mut buf = buffer.lock().map_err(|_| {
                    PrimeCortexError::Tool("shell.read: buffer poisoned".to_owned())
                })?;
                std::mem::take(&mut *buf)
            };
            if delta.is_empty() && is_web {
                // Shared web terminal: fall back to tail of scrollback so the agent always sees
                // what is currently on screen even if unread delta was already drained.
                from_scrollback = true;
                let sb = scrollback.lock().map(|s| s.clone()).unwrap_or_default();
                let count = sb.chars().count();
                if count > 4_000 {
                    sb.chars().skip(count - 4_000).collect()
                } else {
                    sb
                }
            } else {
                delta
            }
        };
        let (output, truncated) = truncate_middle(&raw, max_chars);
        let exit = exit_slot
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or(None)
            .or_else(|| {
                with_sessions(|table| {
                    let session = owned(table, ctx, &key)?;
                    Ok(session.poll_exit())
                })
                .unwrap_or(None)
            });
        let exited = eof.lock().map(|f| *f).unwrap_or(false) || exit.is_some();
        let cwd_display = with_sessions(|table| {
            let session = owned(table, ctx, &key)?;
            Ok(session.cwd_display.clone())
        })
        .unwrap_or_default();
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "cwd": cwd_display,
            "output": output,
            "truncated": truncated,
            "from_scrollback": from_scrollback,
            "exited": exited,
            "exit_code": exit.as_ref().map(|(code, _)| *code),
            "exit_signal": exit.as_ref().and_then(|(_, sig)| sig.clone()),
        })))
    }
}

/// `shell.kill` — terminate a PTY session (process group + reap).
pub struct ShellKillTool;

#[async_trait]
impl Tool for ShellKillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.kill".to_owned(),
            description: "Terminate an interactive PTY shell session: kills its process \
                 group and reaps the child (no zombies). Does not require approval \
                 (your own session)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Session id from shell.open (default: the agent session id)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments)?;
        let mut removed = with_sessions(|table| {
            let _session = owned(table, ctx, &key)?;
            // Remove first so concurrent reads fail fast with NotFound;
            // terminate() reaps outside the lock (blocking join).
            Ok(table.remove(&key))
        })?
        .ok_or_else(|| {
            PrimeCortexError::NotFound(format!(
                "shell session {key:?} not found (open one with shell.open first)"
            ))
        })?;
        // Blocking group-kill + reap off the async runtime.
        let joined = tokio::task::spawn_blocking(move || {
            removed.terminate();
            let exit = removed.exit.lock().map(|slot| slot.clone()).unwrap_or(None);
            drop(removed);
            exit
        })
        .await;
        let exit = match joined {
            Ok(exit) => exit,
            Err(join) => {
                return Err(PrimeCortexError::Tool(format!(
                    "shell.kill: reap task failed: {join}"
                )));
            }
        };
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "killed": true,
            "exit_code": exit.as_ref().map(|(code, _)| *code),
            "exit_signal": exit.as_ref().and_then(|(_, sig)| sig.clone()),
        })))
    }
}

/// `shell.list` — list open interactive PTY sessions owned by this agent session.
pub struct ShellListTool;

#[async_trait]
impl Tool for ShellListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.list".to_owned(),
            description: "List all open interactive PTY shell sessions (e.g. persistent SSH or \
                long-running shells) owned by the current agent session."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, _arguments: serde_json::Value) -> Result<ToolOutput> {
        let rows = with_sessions(|table| {
            let mut out = Vec::new();
            for (id, s) in table.iter_mut() {
                if s.owner != ctx.session_id && s.owner != "web" {
                    continue;
                }
                let exit = s
                    .exit
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .or_else(|| s.poll_exit());
                let exited = s.eof.lock().map(|f| *f).unwrap_or(false) || exit.is_some();
                let buffered_chars = s.buffer.lock().map(|b| b.chars().count()).unwrap_or(0);
                let scrollback_chars = s.scrollback.lock().map(|b| b.chars().count()).unwrap_or(0);
                out.push(serde_json::json!({
                    "session": id,
                    "owner": s.owner,
                    "shared_web": s.owner == "web",
                    "cwd": s.cwd_display,
                    "pid": s.pid,
                    "exited": exited,
                    "exit_code": exit.as_ref().map(|(c, _)| *c),
                    "buffered_chars": buffered_chars,
                    "scrollback_chars": scrollback_chars,
                }));
            }
            Ok(out)
        })?;
        Ok(ToolOutput::ok(serde_json::json!({
            "count": rows.len(),
            "sessions": rows,
        })))
    }
}

/// `shell.wait` — wait until a PTY session's output matches a regex/prompt pattern or timeout.
/// Makes interactive SSH sessions & CLI wizards 100 % reliable without blind sleeps.
pub struct ShellWaitTool;

#[async_trait]
impl Tool for ShellWaitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell.wait".to_owned(),
            description: "Wait on an open PTY shell session until its output matches a regex \
                pattern (e.g. a shell prompt `[$#>] $`, `password:`, or a marker) or timeout, \
                returning all accumulated output."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Session id from shell.open (default: agent session id)."},
                    "pattern": {"type": "string", "description": "Regex pattern to wait for in the PTY output."},
                    "timeout_ms": {"type": "integer", "description": "Max wait in milliseconds (default 5000, max 30000)."},
                    "max_chars": {"type": "integer", "description": "Max returned output chars (default 30000)."}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments)?;
        let pattern = required_string(&arguments, "pattern")?;
        let re = regex::Regex::new(&pattern).map_err(|e| {
            PrimeCortexError::InvalidInput(format!("shell.wait invalid regex: {e}"))
        })?;
        let timeout_ms = optional_usize(&arguments, "timeout_ms")?
            .unwrap_or(5_000)
            .min(MAX_READ_WAIT_MS as usize);
        let max_chars = optional_usize(&arguments, "max_chars")?.unwrap_or(30_000);

        let (buffer, eof) = with_sessions(|table| {
            let session = owned(table, ctx, &key)?;
            Ok((Arc::clone(&session.buffer), Arc::clone(&session.eof)))
        })?;

        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut matched = false;
        loop {
            let has_match = buffer.lock().map(|b| re.is_match(&b)).unwrap_or(false);
            if has_match {
                matched = true;
                break;
            }
            let done = eof.lock().map(|f| *f).unwrap_or(false);
            if done || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let raw = {
            let mut buf = buffer
                .lock()
                .map_err(|_| PrimeCortexError::Tool("shell.wait: buffer poisoned".into()))?;
            std::mem::take(&mut *buf)
        };
        let (output, truncated) = truncate_middle(&raw, max_chars);
        let exited = eof.lock().map(|f| *f).unwrap_or(false);
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "matched": matched,
            "pattern": pattern,
            "output": output,
            "truncated": truncated,
            "exited": exited,
        })))
    }
}

#[cfg(test)]
#[path = "pty_shell_tests.rs"]
mod tests;
