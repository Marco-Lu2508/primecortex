//! `programmatic` — RLM-style persistent Python REPL tool (Prime RLM pattern).
//!
//! One tool call = one snippet evaluated **inside a persistent
//! `python3 -u` REPL process** whose variables survive across calls
//! (context as a program variable, REPL as state — the Recursive
//! Language Model shape). The REPL prelude defines:
//! - `rlm.spawn(kind, task)` — queues a subagent request and returns
//!   `{"queued": kind, "task": task}`; the *host* (this Rust process)
//!   drains queued spawns after each call and reports them in the tool
//!   output (`spawns`). Honest limit: Python-side `spawn` does not run
//!   a subagent synchronously — spawning is host work, aggregated here.
//! - `rlm.harness` — a JSON-lines CRUD shim over the harness files:
//!   `rlm.harness_create(kind, key, value)`, `rlm.harness_read(kind,
//!   key)`, `rlm.harness_update(kind, key, value)`,
//!   `rlm.harness_delete(kind, key)`, `rlm.harness_list(kind)`. Each
//!   call appends one JSON line to the REPL's stdin; the Rust host
//!   applies it against the harness state (audited, trigger
//!   `"rlm:programmatic"`) and answers on stdout.
//!
//! **No sandbox promises** (same honesty as Prime's RLM): the REPL
//! runs as the operator's UID with a scrubbed environment and a temp
//! CWD — it is *not* `code.exec`'s OS sandbox. Approval-gated like
//! `code.exec`; output/timeout capped like `code.exec`. Without a
//! local `python3` on `PATH`: honest `Unsupported`, nothing spawned.
//! Sessions are keyed by the owning agent session id (like PTY
//! shell); a killed REPL is restarted by the next call (state lost —
//! reported, never faked).

use super::path::{optional_bool, optional_usize, required_string, truncate_middle};
use super::scrubbed_env;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default per-call timeout (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the per-call timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 300;
/// Output cap per stream (characters), same order as `shell.run`.
const MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on snippet size (bytes).
const MAX_CODE_BYTES: usize = 256 * 1024;
/// Max queued `rlm.spawn` requests drained per call (host-side bound).
const MAX_SPAWNS_PER_CALL: usize = 8;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Host bridge for real recursive subagent execution from the `programmatic`
/// Python REPL (Prime Agent RLM parity).
///
/// `primecortex-tools` sits below `primecortex-core` and `primecortex-orchestrate`
/// in the crate graph, so callers in higher crates implement this trait and attach
/// it via [`ProgrammaticTool::with_bridge`]. When no bridge is attached,
/// `rlm.spawn` falls back to queuing requests in `spawns`.
#[async_trait]
pub trait RlmSpawnBridge: Send + Sync {
    /// Spawn a child subagent turn for `(kind, task)` and return JSON metadata
    /// (typically `{session_id, status, text, ...}`).
    async fn spawn(
        &self,
        ctx: &ToolContext,
        kind: &str,
        task: &str,
        persistent: bool,
    ) -> std::result::Result<serde_json::Value, String>;

    /// Send a follow-up message to an existing persistent child subagent.
    async fn send(
        &self,
        ctx: &ToolContext,
        agent_id: &str,
        message: &str,
    ) -> std::result::Result<serde_json::Value, String>;

    /// Inspect live/persisted state and transcript summary of a child subagent.
    async fn observe(
        &self,
        ctx: &ToolContext,
        agent_id: &str,
    ) -> std::result::Result<serde_json::Value, String>;

    /// List child subagents spawned from this session.
    async fn list_agents(
        &self,
        ctx: &ToolContext,
    ) -> std::result::Result<serde_json::Value, String>;
}

/// The Python prelude installed at REPL start (defines `rlm`, the
/// JSON-lines harness shim, and the marker protocol with the host).
pub const REPL_PRELUDE: &str = r#"
import sys, json, io, contextlib, traceback
_REAL_OUT = sys.stdout
def _pc_send(obj):
    _REAL_OUT.write(json.dumps({"__pc_host__": obj}) + "\n")
    _REAL_OUT.flush()
    line = sys.stdin.readline()
    if not line:
        raise EOFError("host closed the REPL channel")
    return json.loads(line)
class _Rlm:
    def __init__(self):
        self.spawns = []
        self.context = {}
        self._has_bridge = False
    def spawn(self, kind, task, persistent=False):
        if self._has_bridge:
            return _pc_send({"op": "rlm_spawn", "kind": str(kind), "key": "persistent" if persistent else "oneshot", "value": str(task)})
        req = {"queued": str(kind), "task": str(task)}
        self.spawns.append(req)
        return req
    def send(self, agent_id, message):
        return _pc_send({"op": "rlm_send", "kind": "subagents", "key": str(agent_id), "value": str(message)})
    def observe(self, agent_id):
        return _pc_send({"op": "rlm_observe", "kind": "subagents", "key": str(agent_id), "value": ""})
    def list_agents(self):
        return _pc_send({"op": "rlm_list_agents", "kind": "subagents", "key": "", "value": ""})
    def harness_create(self, kind, key, value):
        return _pc_send({"op": "create", "kind": kind, "key": key, "value": value})
    def harness_read(self, kind, key):
        return _pc_send({"op": "read", "kind": kind, "key": key})
    def harness_update(self, kind, key, value):
        return _pc_send({"op": "update", "kind": kind, "key": key, "value": value})
    def harness_delete(self, kind, key):
        return _pc_send({"op": "delete", "kind": kind, "key": key})
    def harness_list(self, kind):
        return _pc_send({"op": "list", "kind": kind})
rlm = _Rlm()
_g = {"__name__": "__main__", "rlm": rlm}
_REAL_OUT.write("__PC_READY__\n")
_REAL_OUT.flush()
_n = 0
while True:
    _line = sys.stdin.readline()
    if not _line:
        break
    _n += 1
    try:
        _req = json.loads(_line)
    except Exception:
        _REAL_OUT.write(json.dumps({"spawns": []}) + "\n")
        _REAL_OUT.write("__PC_END_%d__\n" % _n)
        _REAL_OUT.flush()
        continue
    if "context" in _req and isinstance(_req["context"], dict):
        rlm.context.update(_req["context"])
    if "has_bridge" in _req:
        rlm._has_bridge = bool(_req["has_bridge"])
    _code = _req.get("code", "")
    _buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(_buf):
            exec(compile(_code, "<programmatic>", "exec"), _g)
    except Exception:
        traceback.print_exc(file=_buf)
    _REAL_OUT.write(_buf.getvalue())
    _REAL_OUT.write(json.dumps({"spawns": rlm.spawns}) + "\n")
    rlm.spawns.clear()
    _REAL_OUT.write("__PC_END_%d__\n" % _n)
    _REAL_OUT.flush()
"#;

/// One harness request decoded from the REPL channel.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HostRequest {
    op: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
}

/// One queued `rlm.spawn` request (host-drained after the call).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SpawnRequest {
    queued: String,
    task: String,
}

/// Shared state for one REPL session (keyed by `ToolContext::session_id`).
struct ReplSession {
    child: Child,
    stdin: std::process::ChildStdin,
    /// Stdout lines from the REPL (owned by a reader thread).
    lines_rx: std::sync::mpsc::Receiver<String>,
    marker_seq: u64,
    spawn_log: Vec<SpawnRequest>,
    dead: Arc<AtomicBool>,
    /// Stderr bytes drained by a reader thread (best-effort report).
    stderr_buf: Arc<Mutex<Vec<u8>>>,
}

/// Registry of live REPL sessions (one process per agent session).
static SESSIONS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<ReplSession>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn find_python3() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join("python3");
        #[cfg(unix)]
        let ok = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        #[cfg(not(unix))]
        let ok = candidate.is_file();
        if ok {
            return Some(candidate);
        }
    }
    None
}

fn repl_env(workdir: &Path) -> HashMap<String, String> {
    let mut env = scrubbed_env();
    let home = workdir.to_string_lossy().into_owned();
    env.insert("HOME".to_owned(), home.clone());
    env.insert("TMPDIR".to_owned(), home);
    env.insert("PYTHONUNBUFFERED".to_owned(), "1".to_owned());
    env
}

fn spawn_repl(python: &PathBuf, workdir: &PathBuf) -> Result<ReplSession> {
    let mut cmd = Command::new(python);
    cmd.args(["-u", "-c", REPL_PRELUDE])
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (k, v) in repl_env(workdir) {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY (process-group): `pre_exec` only calls `setpgid`,
        // which is async-signal-safe; same pattern as code.exec.
        unsafe {
            cmd.pre_exec(|| {
                unsafe extern "C" {
                    fn setpgid(pid: i32, pgid: i32) -> i32;
                }
                // SAFETY: plain FFI call with constant args.
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|e| {
        PrimeCortexError::Tool(format!("programmatic: spawn python3 REPL failed: {e}"))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| PrimeCortexError::Tool("programmatic: REPL stdin unavailable".to_owned()))?;
    let stdout = child.stdout.take().ok_or_else(|| {
        PrimeCortexError::Tool("programmatic: REPL stdout unavailable".to_owned())
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        PrimeCortexError::Tool("programmatic: REPL stderr unavailable".to_owned())
    })?;

    // Reader threads own the pipes: the host never blocks unboundedly
    // on stdout (timeout via recv_timeout) or stderr (drained live).
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let mut reader = std::io::BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_thread_buf = Arc::clone(&stderr_buf);
    std::thread::spawn(move || {
        let mut stderr = stderr;
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut buf) = stderr_thread_buf.lock() {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    });

    // Wait for the ready marker (bounded; a broken python never hangs us).
    let ready = rx
        .recv_timeout(Duration::from_secs(5))
        .is_ok_and(|line| line.contains("__PC_READY__"));
    if !ready {
        kill_child(&mut child);
        return Err(PrimeCortexError::Tool(
            "programmatic: python3 REPL did not emit its ready marker".to_owned(),
        ));
    }
    Ok(ReplSession {
        child,
        stdin,
        lines_rx: rx,
        marker_seq: 0,
        spawn_log: Vec::new(),
        dead: Arc::new(AtomicBool::new(false)),
        stderr_buf,
    })
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `programmatic` — RLM-style persistent Python REPL (approval-gated).
pub struct ProgrammaticTool;

impl ProgrammaticTool {
    /// Attach a real subagent spawn/send/observe bridge (used by CLI/core).
    #[must_use]
    pub fn with_bridge(bridge: Arc<dyn RlmSpawnBridge>) -> BridgedProgrammaticTool {
        BridgedProgrammaticTool { bridge }
    }
}

/// `programmatic` wired with an [`RlmSpawnBridge`] for synchronous
/// recursive subagent execution (`rlm.spawn`/`send`/`observe`/`list_agents`).
pub struct BridgedProgrammaticTool {
    bridge: Arc<dyn RlmSpawnBridge>,
}

fn programmatic_definition() -> ToolDefinition {
    ToolDefinition {
        name: "programmatic".to_owned(),
        description: "Evaluate Python code inside a PERSISTENT python3 REPL (RLM-style: \
             variables survive across calls in the same session). The REPL prelude \
             defines rlm.context, rlm.spawn(kind, task, persistent=False), \
             rlm.send(agent_id, message), rlm.observe(agent_id), rlm.list_agents(), \
             and rlm.harness_create/read/update/delete/list (audited as trigger \
             rlm:programmatic). Requires approval. HONEST LIMITS: this is NOT an OS \
             sandbox (no kernel isolation, runs as operator UID with scrubbed env + \
             temp CWD). Without a local python3 it returns Unsupported."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "Python snippet to evaluate in the persistent REPL session."},
                "context": {"type": "object", "description": "Optional dictionary merged into rlm.context before running."},
                "timeout_seconds": {"type": "integer", "description": "Per-call timeout in seconds (default 30, max 300)."},
                "restart": {"type": "boolean", "description": "Kill and restart the REPL session before evaluating (default false; variables are lost)."}
            },
            "required": ["code"],
            "additionalProperties": false
        }),
        requires_approval: true,
        mutates: true,
    }
}

async fn run_programmatic(
    ctx: &ToolContext,
    arguments: serde_json::Value,
    bridge: Option<Arc<dyn RlmSpawnBridge>>,
) -> Result<ToolOutput> {
    let code = required_string(&arguments, "code")?;
    if code.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "programmatic `code` must not be empty".to_owned(),
        ));
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(PrimeCortexError::InvalidInput(format!(
            "programmatic `code` is {} bytes, over the {MAX_CODE_BYTES}-byte cap",
            code.len()
        )));
    }
    let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
        .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;
    let restart = optional_bool(&arguments, "restart", false)?;
    let mut rlm_context = serde_json::json!({
        "cwd": ctx.cwd,
        "session_id": ctx.session_id,
    });
    if let Some(extra) = arguments.get("context").and_then(|v| v.as_object())
        && let Some(map) = rlm_context.as_object_mut()
    {
        for (k, v) in extra {
            map.insert(k.clone(), v.clone());
        }
    }

    let Some(python) = find_python3() else {
        return Err(PrimeCortexError::Unsupported(
            "programmatic: no local python3 executable found on PATH — the RLM REPL \
             needs python3; reinstall python3 or use code.exec (python) with a sandbox \
             backend instead. Nothing was spawned."
                .to_owned(),
        ));
    };

    let ctx_owned = ctx.clone();
    let harness_dir = harness_dir_for(ctx);
    let rt_handle = tokio::runtime::Handle::try_current().ok();
    tokio::task::spawn_blocking(move || {
        run_in_repl(
            &ctx_owned,
            &python,
            &harness_dir,
            &code,
            rlm_context,
            Duration::from_secs(timeout_secs),
            restart,
            bridge.as_deref(),
            rt_handle.as_ref(),
        )
    })
    .await
    .map_err(|e| PrimeCortexError::Tool(format!("programmatic: repl task failed: {e}")))?
}

#[async_trait]
impl Tool for ProgrammaticTool {
    fn definition(&self) -> ToolDefinition {
        programmatic_definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_programmatic(ctx, arguments, None).await
    }
}

#[async_trait]
impl Tool for BridgedProgrammaticTool {
    fn definition(&self) -> ToolDefinition {
        programmatic_definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_programmatic(ctx, arguments, Some(Arc::clone(&self.bridge))).await
    }
}

/// Harness dir for REPL CRUD: the harness lives beside the session
/// data dir. The tool context only carries `cwd` + `session_id`, so
/// the REPL harness root resolves via `PRIMECORTEX_DATA_DIR` (or the
/// default data dir) — the same resolution the CLI uses. The Python
/// shim never touches the filesystem itself; the Rust host applies
/// every request (audited) against this dir.
fn harness_dir_for(_ctx: &ToolContext) -> PathBuf {
    let base = std::env::var_os("PRIMECORTEX_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("primecortex-harness-default"));
    base.join("harness")
}

/// Evaluate `code` in the session's REPL (blocking; runs on the
/// spawn_blocking pool). Applies host harness and RLM spawn requests as they arrive.
#[allow(clippy::too_many_arguments)]
fn run_in_repl(
    ctx: &ToolContext,
    python: &PathBuf,
    harness_dir: &Path,
    code: &str,
    rlm_context: serde_json::Value,
    timeout: Duration,
    restart: bool,
    bridge: Option<&dyn RlmSpawnBridge>,
    rt_handle: Option<&tokio::runtime::Handle>,
) -> Result<ToolOutput> {
    let session_key = ctx.session_id.as_str();
    let mut restart_note = String::new();
    let session = {
        let mut sessions = SESSIONS.lock().expect("repl sessions lock");
        if restart && let Some(old) = sessions.remove(session_key) {
            if let Ok(mut s) = old.lock() {
                kill_child(&mut s.child);
            }
            restart_note = "REPL session restarted by request (previous variables lost)".to_owned();
        }
        // Reuse a live session or spawn a fresh one.
        let existing = sessions.get(session_key).and_then(|s| {
            let mut guard = s.lock().ok()?;
            if guard.child.try_wait().ok().flatten().is_some() {
                None
            } else {
                Some(Arc::clone(s))
            }
        });
        match existing {
            Some(s) => s,
            None => {
                sessions.remove(session_key);
                let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
                let workdir = std::env::temp_dir()
                    .join(format!("primecortex-rlm-{}-{seq}", std::process::id()));
                std::fs::create_dir_all(&workdir).map_err(|e| {
                    PrimeCortexError::Tool(format!("programmatic: create workdir: {e}"))
                })?;
                let fresh = Arc::new(Mutex::new(spawn_repl(python, &workdir)?));
                sessions.insert(session_key.to_owned(), Arc::clone(&fresh));
                if !restart_note.is_empty() {
                    restart_note.push_str("; fresh REPL spawned (no previous state)");
                }
                fresh
            }
        }
    };

    let started = Instant::now();
    let mut guard = session.lock().expect("repl session lock");
    guard.marker_seq += 1;
    let n = guard.marker_seq;
    let end = format!("__PC_END_{n}__");
    // One JSON command line per call (the prelude's eval loop).
    let command = serde_json::json!({
        "code": code,
        "context": rlm_context,
        "has_bridge": bridge.is_some(),
    })
    .to_string();
    if let Err(e) = guard
        .stdin
        .write_all(format!("{command}\n").as_bytes())
        .and_then(|()| guard.stdin.flush())
    {
        guard.dead.store(true, Ordering::SeqCst);
        kill_child(&mut guard.child);
        return Err(PrimeCortexError::Tool(format!(
            "programmatic: write to REPL failed ({e}); session was reset — retry to respawn"
        )));
    }

    let data_root: &Path = harness_dir.parent().unwrap_or(harness_dir);
    let harness = LocalHarness::open(data_root)?;
    let mut out_lines: Vec<String> = Vec::new();
    let mut err_text = String::new();
    let mut timed_out = false;
    loop {
        let Some(remaining) = timeout
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())
        else {
            timed_out = true;
            break;
        };
        match guard.lines_rx.recv_timeout(remaining) {
            Ok(line) => {
                let trimmed = line.trim_end_matches(['\n', '\r']);
                if trimmed.contains("__pc_host__") {
                    // Harness or RLM spawn request: apply + reply on stdin.
                    let reply = apply_host_request(&harness, ctx, bridge, rt_handle, trimmed);
                    let _ = guard.stdin.write_all(format!("{reply}\n").as_bytes());
                    let _ = guard.stdin.flush();
                    continue;
                }
                if trimmed == end {
                    break;
                }
                if line.starts_with("{\"spawns\"") {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed)
                        && let Some(arr) = v.get("spawns").and_then(|s| s.as_array())
                    {
                        for item in arr.iter().take(MAX_SPAWNS_PER_CALL) {
                            if let Ok(req) = serde_json::from_value::<SpawnRequest>(item.clone()) {
                                guard.spawn_log.push(req);
                            }
                        }
                    }
                    continue;
                }
                out_lines.push(trimmed.to_owned());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                err_text = "REPL exited before completing the call".to_owned();
                break;
            }
        }
    }
    if timed_out {
        guard.dead.store(true, Ordering::SeqCst);
        kill_child(&mut guard.child);
        return Ok(ToolOutput::ok(serde_json::json!({
            "exit_code": serde_json::Value::Null,
            "timed_out": true,
            "stdout": out_lines.join("\n"),
            "stderr": format!("programmatic call timed out after {}s; REPL session was killed and will respawn on the next call", timeout.as_secs()),
            "truncated": false,
            "isolation": "none",
            "spawns": [],
            "restart_note": restart_note,
        })));
    }
    if err_text.is_empty()
        && let Ok(buf) = guard.stderr_buf.lock()
        && !buf.is_empty()
    {
        err_text = String::from_utf8_lossy(&buf).into_owned();
    }
    let stdout_text = out_lines.join("\n");
    let (stdout, stdout_cut) = truncate_middle(&stdout_text, MAX_OUTPUT_CHARS);
    let (stderr, stderr_cut) = truncate_middle(&err_text, MAX_OUTPUT_CHARS);
    let spawns: Vec<SpawnRequest> = std::mem::take(&mut guard.spawn_log);
    drop(guard);
    Ok(ToolOutput::ok(serde_json::json!({
        "exit_code": if err_text.trim().is_empty() { serde_json::json!(0) } else { serde_json::json!(1) },
        "timed_out": false,
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_cut || stderr_cut,
        "isolation": "none",
        "spawns": serde_json::to_value(&spawns).unwrap_or(serde_json::json!([])),
        "restart_note": restart_note,
    })))
}

/// Minimal file-backed harness bridge for the RLM host channel.
///
/// `primecortex-tools` sits *below* `primecortex-core` in the crate
/// graph (core depends on tools), so the REPL host cannot call
/// `HarnessState` directly without a cycle. This bridge speaks the
/// SAME on-disk layout (`<data>/harness/...`) and appends audit
/// entries in the SAME JSONL shape (id/kind/op/key/trigger/outcome/
/// before/after/timestamp), so `primecortex harness audit/show` sees
/// RLM-driven mutations exactly like CLI/refine ones — with trigger
/// `"rlm:programmatic"`. The base prompt is refused here too.
struct LocalHarness {
    root: PathBuf,
}

impl LocalHarness {
    fn open(data_dir: &std::path::Path) -> Result<Self> {
        let root = data_dir.join("harness");
        std::fs::create_dir_all(root.join("prompts")).map_err(|e| {
            PrimeCortexError::Tool(format!("programmatic: create harness prompts: {e}"))
        })?;
        std::fs::create_dir_all(root.join("skills")).map_err(|e| {
            PrimeCortexError::Tool(format!("programmatic: create harness skills: {e}"))
        })?;
        let base = root.join("base-prompt.md");
        if !base.exists() {
            // Same default text as primecortex_core::DEFAULT_BASE_PROMPT.
            std::fs::write(&base, "You are PrimeCortex, a fast Rust agent that learns. Use tools when they help; verify with real output.")
                .map_err(|e| PrimeCortexError::Tool(format!("programmatic: write base prompt: {e}")))?;
        }
        Ok(Self { root })
    }

    fn audit_path(&self) -> PathBuf {
        self.root.join("audit.jsonl")
    }

    fn audit_len(&self) -> u64 {
        std::fs::read_to_string(self.audit_path())
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count() as u64)
            .unwrap_or(0)
    }

    fn append_audit(
        &self,
        kind: &str,
        op: &str,
        key: &str,
        before: Option<String>,
        after: Option<String>,
    ) -> Result<String> {
        use std::io::Write as _;
        let seq = self.audit_len();
        let id = format!("audit-{seq}");
        let entry = serde_json::json!({
            "id": id,
            "seq": seq,
            "kind": kind,
            "op": op,
            "key": key,
            "trigger": "rlm:programmatic",
            "outcome": match op {
                "create" => "created",
                "update" => "updated",
                "delete" => "deleted",
                _ => "applied",
            },
            "before": before,
            "after": after,
            "timestamp": chrono_secs(),
        });
        let line = serde_json::to_string(&entry)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: serialize audit: {e}")))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.audit_path())
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: open audit: {e}")))?;
        writeln!(file, "{line}")
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: write audit: {e}")))?;
        Ok(id)
    }

    fn read_raw(&self, kind_tag: &str, key: &str) -> Result<Option<String>> {
        match kind_tag {
            "prompt_notes" => {
                let path = self.root.join("prompts").join(format!("{key}.md"));
                if !path.exists() {
                    return Ok(None);
                }
                Ok(Some(std::fs::read_to_string(&path).map_err(|e| {
                    PrimeCortexError::Tool(format!("programmatic: read prompt note: {e}"))
                })?))
            }
            "memory" => {
                let map = self.load_memory()?;
                Ok(map.get(key).cloned())
            }
            "skills" => {
                let path = self.root.join("skills").join(key).join("SKILL.md");
                if !path.exists() {
                    return Ok(None);
                }
                Ok(Some(std::fs::read_to_string(&path).map_err(|e| {
                    PrimeCortexError::Tool(format!("programmatic: read skill: {e}"))
                })?))
            }
            "subagents" => {
                let map = self.load_subagents()?;
                Ok(map.get(key).and_then(|v| serde_json::to_string(v).ok()))
            }
            _ => Ok(None),
        }
    }

    fn load_memory(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let path = self.root.join("memory.json");
        if !path.exists() {
            return Ok(std::collections::BTreeMap::new());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: read memory: {e}")))?;
        if text.trim().is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        serde_json::from_str(&text)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: corrupt memory: {e}")))
    }

    fn save_memory(&self, map: &std::collections::BTreeMap<String, String>) -> Result<()> {
        let text = serde_json::to_string_pretty(map)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: serialize memory: {e}")))?;
        std::fs::write(self.root.join("memory.json"), text)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: write memory: {e}")))
    }

    fn load_subagents(&self) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
        let path = self.root.join("subagents.json");
        if !path.exists() {
            return Ok(std::collections::BTreeMap::new());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: read subagents: {e}")))?;
        if text.trim().is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        serde_json::from_str(&text)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: corrupt subagents: {e}")))
    }

    fn save_subagents(
        &self,
        map: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<()> {
        let text = serde_json::to_string_pretty(map).map_err(|e| {
            PrimeCortexError::Tool(format!("programmatic: serialize subagents: {e}"))
        })?;
        std::fs::write(self.root.join("subagents.json"), text)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: write subagents: {e}")))
    }

    fn list_keys(&self, kind_tag: &str) -> Result<Vec<String>> {
        match kind_tag {
            "prompt_notes" => {
                let mut out = Vec::new();
                let dir = self.root.join("prompts");
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if let Some(slug) = name.strip_suffix(".md") {
                            out.push(slug.to_owned());
                        }
                    }
                }
                out.sort();
                Ok(out)
            }
            "memory" => Ok(self.load_memory()?.keys().cloned().collect()),
            "skills" => {
                let mut out = Vec::new();
                let dir = self.root.join("skills");
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        if entry.path().join("SKILL.md").exists() {
                            out.push(entry.file_name().to_string_lossy().into_owned());
                        }
                    }
                }
                out.sort();
                Ok(out)
            }
            "subagents" => Ok(self.load_subagents()?.keys().cloned().collect()),
            _ => Ok(Vec::new()),
        }
    }

    fn write_text(&self, path: &std::path::Path, text: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Tool(format!("programmatic: create harness dir: {e}"))
            })?;
        }
        std::fs::write(path, text)
            .map_err(|e| PrimeCortexError::Tool(format!("programmatic: write harness file: {e}")))
    }

    /// Apply one CRUD op; returns the audit id (or the read value JSON).
    fn apply(&self, op: &str, kind_tag: &str, key: &str, value: &str) -> Result<String> {
        if kind_tag == "base_prompt" {
            return Err(PrimeCortexError::PermissionDenied(
                "programmatic: the base prompt (ρ₀) is immutable — RLM harness writes refused"
                    .to_owned(),
            ));
        }
        match op {
            "read" => Ok(self
                .read_raw(kind_tag, key)?
                .unwrap_or_else(|| "null".to_owned())),
            "list" => Ok(serde_json::to_string(&self.list_keys(kind_tag)?)
                .unwrap_or_else(|_| "[]".to_owned())),
            "create" | "update" => {
                let before = self.read_raw(kind_tag, key)?;
                if op == "create" && before.is_some() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "programmatic: {kind_tag} key {key:?} already exists (use update)"
                    )));
                }
                if op == "update" && before.is_none() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "programmatic: {kind_tag} key {key:?} does not exist (use create)"
                    )));
                }
                self.restore(kind_tag, key, Some(value))?;
                self.append_audit(kind_tag, op, key, before, Some(value.to_owned()))
            }
            "delete" => {
                let before = self.read_raw(kind_tag, key)?;
                if before.is_none() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "programmatic: {kind_tag} key {key:?} does not exist"
                    )));
                }
                self.restore(kind_tag, key, None)?;
                self.append_audit(kind_tag, "delete", key, before, None)
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "programmatic: unknown harness op {other:?}"
            ))),
        }
    }

    fn restore(&self, kind_tag: &str, key: &str, value: Option<&str>) -> Result<()> {
        match kind_tag {
            "prompt_notes" => {
                let path = self.root.join("prompts").join(format!("{key}.md"));
                match value {
                    Some(text) => self.write_text(&path, text),
                    None => {
                        if path.exists() {
                            std::fs::remove_file(&path).map_err(|e| {
                                PrimeCortexError::Tool(format!(
                                    "programmatic: delete prompt note: {e}"
                                ))
                            })?;
                        }
                        Ok(())
                    }
                }
            }
            "skills" => match value {
                Some(text) => {
                    self.write_text(&self.root.join("skills").join(key).join("SKILL.md"), text)
                }
                None => {
                    let dir = self.root.join("skills").join(key);
                    if dir.exists() {
                        std::fs::remove_dir_all(&dir).map_err(|e| {
                            PrimeCortexError::Tool(format!("programmatic: delete skill: {e}"))
                        })?;
                    }
                    Ok(())
                }
            },
            "memory" => {
                let mut map = self.load_memory()?;
                match value {
                    Some(text) => {
                        map.insert(key.to_owned(), text.to_owned());
                    }
                    None => {
                        map.remove(key);
                    }
                }
                self.save_memory(&map)
            }
            "subagents" => {
                let mut map = self.load_subagents()?;
                match value {
                    Some(text) => {
                        let parsed: serde_json::Value =
                            serde_json::from_str(text).map_err(|e| {
                                PrimeCortexError::InvalidInput(format!(
                                    "programmatic: subagent value must be JSON: {e}"
                                ))
                            })?;
                        map.insert(key.to_owned(), parsed);
                    }
                    None => {
                        map.remove(key);
                    }
                }
                self.save_subagents(&map)
            }
            _ => Err(PrimeCortexError::InvalidInput(format!(
                "programmatic: unknown harness kind {kind_tag:?}"
            ))),
        }
    }
}

fn chrono_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Apply one `__pc_host__` JSON-lines request against the local
/// harness or RLM spawn bridge and return the JSON reply line for the REPL
/// (never panics: errors are returned as `{"error": "..."}` so
/// Python sees them as values).
fn apply_host_request(
    harness: &LocalHarness,
    ctx: &ToolContext,
    bridge: Option<&dyn RlmSpawnBridge>,
    rt_handle: Option<&tokio::runtime::Handle>,
    line: &str,
) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return "{\"error\": \"unparseable host request\"}".to_owned();
    };
    let Some(req_value) = value.get("__pc_host__") else {
        return "{\"error\": \"missing __pc_host__ payload\"}".to_owned();
    };
    let Ok(req) = serde_json::from_value::<HostRequest>(req_value.clone()) else {
        return "{\"error\": \"malformed host request\"}".to_owned();
    };
    if matches!(
        req.op.as_str(),
        "rlm_spawn" | "rlm_send" | "rlm_observe" | "rlm_list_agents"
    ) {
        let (Some(bridge), Some(handle)) = (bridge, rt_handle) else {
            return "{\"error\": \"rlm subagent bridge not attached on this host\"}".to_owned();
        };
        let res = match req.op.as_str() {
            "rlm_spawn" => {
                let persistent = req.key == "persistent";
                handle.block_on(bridge.spawn(ctx, &req.kind, &req.value, persistent))
            }
            "rlm_send" => handle.block_on(bridge.send(ctx, &req.key, &req.value)),
            "rlm_observe" => handle.block_on(bridge.observe(ctx, &req.key)),
            "rlm_list_agents" => handle.block_on(bridge.list_agents(ctx)),
            _ => unreachable!(),
        };
        return match res {
            Ok(val) => serde_json::to_string(&serde_json::json!({"ok": val}))
                .unwrap_or_else(|_| "{\"ok\": null}".to_owned()),
            Err(err) => serde_json::to_string(&serde_json::json!({"error": err}))
                .unwrap_or_else(|_| "{\"error\": \"bridge error\"}".to_owned()),
        };
    }
    // Normalize kind spellings to the harness tags.
    let kind_tag = match req.kind.trim().to_ascii_lowercase().as_str() {
        "prompt_notes" | "prompts" | "prompt" => "prompt_notes",
        "memory" => "memory",
        "skills" | "skill" => "skills",
        "subagents" | "subagent" | "g" => "subagents",
        "base_prompt" | "base" => "base_prompt",
        _ => "",
    };
    if kind_tag.is_empty() {
        return "{\"error\": \"unknown harness kind\"}".to_owned();
    }
    match harness.apply(&req.op, kind_tag, &req.key, &req.value) {
        Ok(value) => serde_json::to_string(&serde_json::json!({"ok": value}))
            .unwrap_or_else(|_| "{\"ok\": null}".to_owned()),
        Err(e) => serde_json::to_string(&serde_json::json!({"error": e.to_string()}))
            .unwrap_or_else(|_| "{\"error\": \"harness error\"}".to_owned()),
    }
}

#[cfg(test)]
#[path = "programmatic_tests.rs"]
mod tests;
