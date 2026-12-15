//! Daemon mode: `primecortex daemon start|status|stop|attach`.
//!
//! Honest design (no systemd dependency, no IPC protocol invention):
//! - `start` spawns a detached child process (`primecortex daemon
//!   run`, itself — resolved via `std::env::current_exe`) with its own
//!   log file and PID file in the data dir. The child detaches from
//!   the terminal (stdin closed, stdout/stderr to the log) and runs
//!   the keep-alive loop: it heartbeats the PID file (mtime = liveness
//!   proof), evaluates heartbeat definitions, and logs schedule/job
//!   inventory. Sessions persist in the session store already, so a
//!   daemon restart never loses them; the daemon additionally fires
//!   due *enabled* heartbeats with a configured prompt, deny-by-default
//!   (no approver attached: gated tools stay refused).
//! - `status` reads the PID file, checks the PID against the live
//!   process table (`kill(pid, 0)` probe on Unix) and reports the
//!   daemon log path + heartbeat count. A stale PID file is reported
//!   as such (and cleaned by `stop`).
//! - `stop` sends SIGTERM to the daemon PID (Unix; `TerminateProcess`
//!   is not used — on non-Unix `stop` reports honestly), waits briefly
//!   for the PID file to disappear/prune, and removes stale files.
//! - `attach` follows the daemon log (`tail`-style line following
//!   until interrupted) plus live status lines — the supported way to
//!   watch turn output from a detached daemon without a TTY push
//!   channel. It is a log follower, not a bidirectional terminal.
//!
//! Files (all inside the data dir): `daemon.pid`, `daemon.log`,
//! `daemon-heartbeats.json`, `daemon-heartbeat-state.json`
//! (last-fired instants per heartbeat id, CLI-28).
//! The daemon never writes outside the data dir and never requires
//! root/systemd. On hosts without `kill(pid, 0)` semantics (non-Unix)
//! liveness falls back to PID-file presence — reported as degraded.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// PID file name inside the data dir.
pub const DAEMON_PID_FILE: &str = "daemon.pid";
/// Log file name inside the data dir.
pub const DAEMON_LOG_FILE: &str = "daemon.log";
/// Default keep-alive tick.
pub const DEFAULT_DAEMON_INTERVAL: Duration = Duration::from_secs(5);
/// Heartbeat-file name inside the data dir (optional JSON list of
/// `{id, prompt, interval_seconds}` objects; seeded by `start` only
/// when the operator provides `--heartbeat "id|prompt|seconds"`).
pub const DAEMON_HEARTBEATS_FILE: &str = "daemon-heartbeats.json";
/// Minimum heartbeat interval (seconds). Shorter intervals are
/// clamped up to this on load (and rejected by the spec parser):
/// a 1-second-scale heartbeat loop burns a full agent turn budget
/// without bound.
pub const MIN_HEARTBEAT_INTERVAL_SECS: u64 = 60;
/// Heartbeat last-fired state file inside the data dir (CLI-28): a
/// JSON object mapping heartbeat id → unix-seconds last fired,
/// persisted by the loop so a restart does not re-fire every
/// heartbeat immediately.
pub const DAEMON_HEARTBEAT_STATE_FILE: &str = "daemon-heartbeat-state.json";
/// Wall-clock bound for one heartbeat turn (CLI-28): a hung
/// provider/tool call times out instead of stalling the daemon
/// loop (and its pid-file liveness heartbeat) indefinitely.
pub const HEARTBEAT_TURN_TIMEOUT: Duration = Duration::from_secs(300);

/// One heartbeat definition the daemon fires.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DaemonHeartbeat {
    /// Stable id.
    pub id: String,
    /// Prompt handed to the agent on each wake.
    pub prompt: String,
    /// Wake interval in seconds.
    pub interval_seconds: u64,
}

/// Where the daemon keeps its files.
#[derive(Debug, Clone)]
pub struct DaemonPaths {
    /// Data dir root.
    pub data_dir: PathBuf,
}

impl DaemonPaths {
    /// Paths under `data_dir`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// PID file path.
    #[must_use]
    pub fn pid_file(&self) -> PathBuf {
        self.data_dir.join(DAEMON_PID_FILE)
    }

    /// Log file path.
    #[must_use]
    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join(DAEMON_LOG_FILE)
    }

    /// Heartbeat definitions file path.
    #[must_use]
    pub fn heartbeats_file(&self) -> PathBuf {
        self.data_dir.join(DAEMON_HEARTBEATS_FILE)
    }

    /// Heartbeat last-fired state file path (CLI-28).
    #[must_use]
    pub fn heartbeat_state_file(&self) -> PathBuf {
        self.data_dir.join(DAEMON_HEARTBEAT_STATE_FILE)
    }
}

/// Environment variable carrying the daemon identity token from
/// `spawn_daemon` to the detached child (which echoes it into the
/// PID file's second line).
pub const DAEMON_TOKEN_ENV: &str = "PRIMECORTEX_DAEMON_TOKEN";

/// Read the daemon PID from the PID file (`None` = no daemon record).
/// The file format is `<pid> <token>\n` (token optional); only the
/// first whitespace-separated field is the PID (legacy pid-only
/// files parse identically).
#[must_use]
pub fn read_pid(paths: &DaemonPaths) -> Option<u32> {
    let text = std::fs::read_to_string(paths.pid_file()).ok()?;
    text.split_whitespace().next()?.parse::<u32>().ok()
}

/// Read the identity token from the PID file (second field, when
/// present; legacy two-line files are accepted too).
#[must_use]
pub fn read_pid_token(paths: &DaemonPaths) -> Option<String> {
    let text = std::fs::read_to_string(paths.pid_file()).ok()?;
    let mut fields = text.split_whitespace();
    let _pid = fields.next()?;
    if let Some(token) = fields.next() {
        return Some(token.to_owned());
    }
    text.lines()
        .nth(1)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Write the PID file (`<pid> <token>\n` when a token is given,
/// plain `<pid>\n` otherwise). The first whitespace-separated token
/// is always the PID, so external tools parsing the whole file as
/// a number with a trailing-line trim keep working via the first
/// field (legacy pid-only files parse identically).
fn write_pid_file(paths: &DaemonPaths, pid: u32, token: Option<&str>) -> std::io::Result<()> {
    let body = match token {
        Some(t) => format!("{pid} {t}\n"),
        None => format!("{pid}\n"),
    };
    std::fs::write(paths.pid_file(), body)
}

/// Whether `pid` still belongs to our daemon process.
///
/// Guards `stop` against PID reuse (a recycled PID must never be
/// signalled just because a stale PID file names it):
/// - pid <= 1 is never ours;
/// - Linux: `/proc/<pid>/cmdline` must contain both our binary
///   (the current exe's file name, or a `primecortex` binary) and a
///   `daemon` argument;
/// - elsewhere: the PID file must carry the identity token that
///   `spawn_daemon` handed to the daemon child (which echoes it
///   into the file). This is weaker than the Linux check — there
///   is no portable way to inspect another process's arguments —
///   but a token-less recycled PID is still refused.
#[must_use]
pub fn pid_belongs_to_daemon(pid: u32, token: Option<&str>) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // The token is not needed where /proc lookup is available.
        let _ = token;
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let has_daemon_arg = args.iter().any(|a| a == "daemon");
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        let binary_matches = args.first().is_some_and(|argv0| {
            let base = std::path::Path::new(argv0)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            base.contains("primecortex") || exe_name.as_deref().is_some_and(|name| name == base)
        });
        has_daemon_arg && binary_matches
    }
    #[cfg(not(target_os = "linux"))]
    {
        token.is_some_and(|t| !t.trim().is_empty())
    }
}

/// Whether `pid` names a live process.
///
/// Unix probe: `kill(pid, 0)` — success (or EPERM, which also proves
/// existence) means alive; ESRCH means dead. Non-Unix: PID-file
/// presence is the only signal available here, reported as alive.
#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signal 0 is a pure existence probe; no state touched.
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        // EPERM: process exists but is owned by someone else.
        err.raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Live status snapshot for `daemon status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatus {
    /// PID from the PID file (`None` = not running / no record).
    pub pid: Option<u32>,
    /// Whether that PID is currently alive.
    pub alive: bool,
    /// True when a PID file exists but the process is gone (stale).
    pub stale: bool,
    /// Log file path.
    pub log_file: PathBuf,
    /// Number of heartbeat definitions the daemon would fire.
    pub heartbeats: usize,
    /// Whether the log file exists.
    pub log_exists: bool,
}

/// Snapshot the daemon status for `paths`.
#[must_use]
pub fn daemon_status(paths: &DaemonPaths) -> DaemonStatus {
    let pid = read_pid(paths);
    // WEB-16: liveness alone is not enough — a recycled PID (live
    // process, not our daemon) must read as stale, matching the
    // identity check `stop` performs before signalling.
    let token = read_pid_token(paths);
    let alive = pid.is_some_and(|p| pid_alive(p) && pid_belongs_to_daemon(p, token.as_deref()));
    DaemonStatus {
        pid,
        alive,
        stale: pid.is_some() && !alive,
        log_file: paths.log_file(),
        heartbeats: load_heartbeats(paths).map_or(0, |v| v.len()),
        log_exists: paths.log_file().exists(),
    }
}

/// Load heartbeat definitions (`[]` when the file is absent/malformed —
/// a malformed file never prevents the daemon from starting; the
/// daemon logs the problem instead).
/// Intervals below [`MIN_HEARTBEAT_INTERVAL_SECS`] are clamped up.
#[must_use]
pub fn load_heartbeats(paths: &DaemonPaths) -> Option<Vec<DaemonHeartbeat>> {
    let text = std::fs::read_to_string(paths.heartbeats_file()).ok()?;
    parse_heartbeats_text(&text).ok()
}

/// Load heartbeat definitions with the failure reason preserved:
/// absent file → `Ok(vec![])`; unreadable/malformed file → `Err`
/// describing the problem (the daemon loop logs it instead of
/// silently ignoring a corrupt config). Intervals are clamped to
/// at least [`MIN_HEARTBEAT_INTERVAL_SECS`].
pub fn load_heartbeats_detailed(paths: &DaemonPaths) -> Result<Vec<DaemonHeartbeat>, String> {
    match std::fs::read_to_string(paths.heartbeats_file()) {
        Ok(text) => parse_heartbeats_text(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("read {}: {e}", paths.heartbeats_file().display())),
    }
}

fn parse_heartbeats_text(text: &str) -> Result<Vec<DaemonHeartbeat>, String> {
    let mut heartbeats: Vec<DaemonHeartbeat> =
        serde_json::from_str(text).map_err(|e| format!("parse heartbeats config: {e}"))?;
    for hb in &mut heartbeats {
        if hb.interval_seconds < MIN_HEARTBEAT_INTERVAL_SECS {
            hb.interval_seconds = MIN_HEARTBEAT_INTERVAL_SECS;
        }
    }
    Ok(heartbeats)
}

/// Environment variable bounding one heartbeat turn
/// (`PRIMECORTEX_DAEMON_HEARTBEAT_TIMEOUT_SECS`).
pub const DAEMON_HEARTBEAT_TIMEOUT_ENV: &str = "PRIMECORTEX_DAEMON_HEARTBEAT_TIMEOUT_SECS";

/// Per-heartbeat turn timeout (WEB-17): env override
/// ([`DAEMON_HEARTBEAT_TIMEOUT_ENV`], seconds, `>0`) or ten tick
/// intervals (the 5s default tick bounds a stalled heartbeat at
/// 50s instead of wedging the loop forever).
#[must_use]
pub fn daemon_heartbeat_timeout(interval: Duration) -> Duration {
    std::env::var(DAEMON_HEARTBEAT_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| interval * 10)
}

/// Next tick on a fixed raster: `scheduled + interval`, or
/// `now + interval` when that slot was already missed (no catch-up
/// bursts; the raster does not drift with turn durations).
#[must_use]
pub fn advance_tick(
    scheduled: tokio::time::Instant,
    interval: Duration,
    now: tokio::time::Instant,
) -> tokio::time::Instant {
    let next = scheduled + interval;
    if next > now { next } else { now + interval }
}

/// Write heartbeat definitions (creates the data dir).
pub fn save_heartbeats(paths: &DaemonPaths, heartbeats: &[DaemonHeartbeat]) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let text = serde_json::to_string_pretty(heartbeats).unwrap_or_else(|_| "[]".to_owned());
    std::fs::write(paths.heartbeats_file(), text)
}

/// Current unix seconds (0 before the epoch / on clock failure).
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Load persisted heartbeat last-fired instants (CLI-28): absent
/// file → empty map; unreadable/malformed → `Err` with the reason
/// (the loop logs it and starts fresh, like a corrupt config).
pub fn load_heartbeat_state(
    paths: &DaemonPaths,
) -> Result<std::collections::HashMap<String, i64>, String> {
    match std::fs::read_to_string(paths.heartbeat_state_file()) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            format!(
                "parse heartbeat state {}: {e}",
                paths.heartbeat_state_file().display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(std::collections::HashMap::new()),
        Err(e) => Err(format!(
            "read {}: {e}",
            paths.heartbeat_state_file().display()
        )),
    }
}

/// Persist heartbeat last-fired instants (creates the data dir).
pub fn save_heartbeat_state(
    paths: &DaemonPaths,
    state: &std::collections::HashMap<String, i64>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let text = serde_json::to_string(state).unwrap_or_else(|_| "{}".to_owned());
    std::fs::write(paths.heartbeat_state_file(), text)
}

/// Whether a heartbeat is due at `now_unix` given its last firing
/// (CLI-28): never fired → due; otherwise due once the interval
/// has elapsed since the (possibly persisted) last firing.
fn heartbeat_due(last_fired_unix: Option<i64>, interval_seconds: u64, now_unix: i64) -> bool {
    match last_fired_unix {
        None => true,
        Some(at) => {
            now_unix.saturating_sub(at) >= i64::try_from(interval_seconds).unwrap_or(i64::MAX)
        }
    }
}

/// Outcome of one bounded heartbeat turn (CLI-28).
#[derive(Debug)]
enum HeartbeatTurnOutcome {
    /// Turn finished (carries steps + answer length for the log).
    Completed {
        /// Agent steps the turn ran.
        steps: usize,
        /// Answer text length in chars.
        chars: usize,
    },
    /// Turn returned an error.
    Failed(String),
    /// Turn exceeded its wall-clock bound and was dropped.
    TimedOut,
}

/// Run one heartbeat turn bounded by `timeout` (CLI-28): a hung
/// provider/tool call is cut off at the deadline instead of
/// stalling the daemon loop indefinitely.
async fn run_heartbeat_turn(
    agent: &Agent,
    history: &mut Vec<Message>,
    prompt: &str,
    ctx: &ToolContext,
    timeout: Duration,
) -> HeartbeatTurnOutcome {
    match tokio::time::timeout(timeout, agent.run_turn(history, prompt.to_owned(), ctx)).await {
        Ok(Ok(out)) => HeartbeatTurnOutcome::Completed {
            steps: out.steps,
            chars: out.text.len(),
        },
        Ok(Err(e)) => HeartbeatTurnOutcome::Failed(e.to_string()),
        Err(_) => HeartbeatTurnOutcome::TimedOut,
    }
}

/// Parse a `--heartbeat "id|prompt|seconds"` spec.
pub fn parse_heartbeat_spec(spec: &str) -> Option<DaemonHeartbeat> {
    let mut parts = spec.splitn(3, '|');
    let id = parts.next()?.trim().to_owned();
    let prompt = parts.next()?.trim().to_owned();
    let interval_seconds: u64 = parts.next()?.trim().parse().ok()?;
    if id.is_empty() || prompt.is_empty() || interval_seconds < MIN_HEARTBEAT_INTERVAL_SECS {
        return None;
    }
    Some(DaemonHeartbeat {
        id,
        prompt,
        interval_seconds,
    })
}

/// Spawn the detached daemon child (`primecortex daemon run`) and
/// return its PID. The child gets stdin from null and stdout/stderr
/// appended to the daemon log; it writes its own PID file.
pub fn spawn_daemon(paths: &DaemonPaths, interval_seconds: u64) -> std::io::Result<u32> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let exe = std::env::current_exe()?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log_file())?;
    let log_err = log.try_clone()?;
    let mut cmd = std::process::Command::new(exe);
    // Identity token: the child echoes it into the PID file, and
    // `stop` verifies the recorded PID still belongs to our daemon
    // before signalling (PID-reuse guard; see `pid_belongs_to_daemon`).
    let token = uuid::Uuid::new_v4().to_string();
    cmd.env(DAEMON_TOKEN_ENV, &token);
    cmd.args(["daemon", "run"])
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .arg("--interval")
        .arg(interval_seconds.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY (setsid): `setsid` is async-signal-safe and detaches
        // the child from the controlling terminal/session.
        unsafe {
            cmd.pre_exec(|| {
                unsafe extern "C" {
                    fn setsid() -> i32;
                }
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = cmd.spawn()?;
    Ok(child.id())
}

/// Stop the daemon named by the PID file: SIGTERM, brief wait, stale
/// cleanup. Returns the PID that was signalled (or `Ok(None)` when no
/// daemon was recorded / already stale).
pub fn stop_daemon(paths: &DaemonPaths) -> std::io::Result<Option<u32>> {
    let Some(pid) = read_pid(paths) else {
        return Ok(None);
    };
    if !pid_alive(pid) {
        let _ = std::fs::remove_file(paths.pid_file());
        return Ok(None);
    }
    // PID-reuse guard: never signal a PID that no longer belongs to
    // our daemon. A mismatch is treated like a stale record (clean
    // the file, signal nothing).
    let token = read_pid_token(paths);
    if !pid_belongs_to_daemon(pid, token.as_deref()) {
        let _ = std::fs::remove_file(paths.pid_file());
        return Ok(None);
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: SIGTERM (15) to the recorded daemon PID only.
        let rc = unsafe { kill(pid as i32, 15) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Brief grace period for the daemon to clean up.
        for _ in 0..20 {
            if !pid_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if pid_alive(pid) && pid_belongs_to_daemon(pid, token.as_deref()) {
            // Escalate honestly: SIGKILL after the grace period,
            // re-verified (the PID may have been recycled meanwhile).
            // SAFETY: SIGKILL (9) to the same recorded PID.
            let _ = unsafe { kill(pid as i32, 9) };
        }
        let _ = std::fs::remove_file(paths.pid_file());
        Ok(Some(pid))
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "daemon stop is supported on Unix (SIGTERM); on this platform \
             stop the daemon process manually (remove daemon.pid afterwards)",
        ))
    }
}

/// The keep-alive loop body (run by the detached `daemon run` child).
///
/// Every tick: rewrite the PID file (mtime = liveness heartbeat), fire
/// due enabled heartbeats as agent turns, and append a status line to
/// the log (which is this process's stdout). Stops when its PID file
/// disappears or its PID no longer matches (i.e. `daemon stop` won)
/// or when the process is signalled.
pub async fn run_daemon_loop(
    paths: DaemonPaths,
    interval: Duration,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
) -> std::io::Result<()> {
    let my_pid = std::process::id();
    std::fs::create_dir_all(&paths.data_dir)?;
    // Echo the identity token handed over by `spawn_daemon` (or mint
    // one when started directly) so `stop` can verify this PID.
    let token = std::env::var(DAEMON_TOKEN_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    write_pid_file(&paths, my_pid, Some(&token))?;
    let agent = Agent::new(provider, tools, cfg);
    // WEB-17: bound each heartbeat turn so a stalled provider
    // stream cannot wedge the loop (later ticks + PID-file
    // refresh would otherwise never happen). The bound is
    // env-configurable (`PRIMECORTEX_DAEMON_HEARTBEAT_TIMEOUT_SECS`,
    // default ten tick intervals) via `daemon_heartbeat_timeout`.
    let heartbeat_timeout = daemon_heartbeat_timeout(interval);
    // CLI-28: last-fired instants persist across restarts (unix
    // seconds per heartbeat id); a corrupt state file logs and
    // starts fresh instead of preventing the daemon from running.
    let mut last_fired: std::collections::HashMap<String, i64> = match load_heartbeat_state(&paths)
    {
        Ok(state) => state,
        Err(e) => {
            println!("daemon heartbeat state error: {e} (starting fresh)");
            std::collections::HashMap::new()
        }
    };
    println!(
        "primecortex daemon {my_pid} started (data={}, interval={}s)",
        paths.data_dir.display(),
        interval.as_secs()
    );
    // Fixed tick raster: ticks are scheduled from the previous tick,
    // not from whenever the last turn finished (no drift).
    let mut next_tick = tokio::time::Instant::now() + interval;
    loop {
        // External stop signal: pid file removed or PID changed.
        match read_pid(&paths) {
            Some(pid) if pid == my_pid => {}
            _ => {
                println!("primecortex daemon {my_pid} stopping (pid file gone/changed)");
                return Ok(());
            }
        }
        // Liveness heartbeat: refresh pid-file mtime each tick.
        let _ = write_pid_file(&paths, my_pid, Some(&token));
        let heartbeats = match load_heartbeats_detailed(&paths) {
            Ok(hbs) => hbs,
            Err(e) => {
                println!("daemon heartbeat config error: {e} (continuing without heartbeats)");
                Vec::new()
            }
        };
        for hb in &heartbeats {
            let due = heartbeat_due(
                last_fired.get(&hb.id).copied(),
                hb.interval_seconds,
                now_unix(),
            );
            if due {
                let mut history: Vec<Message> = Vec::new();
                let ctx = ToolContext {
                    cwd: cwd.clone(),
                    session_id: format!("daemon-hb-{}", hb.id),
                };
                println!(
                    "daemon heartbeat {} firing ({}s interval)",
                    hb.id, hb.interval_seconds
                );
                // Bounded turn (CLI-28 helper) at the WEB-17
                // configurable bound: a hung provider/tool call
                // times out instead of stalling the loop forever.
                match run_heartbeat_turn(&agent, &mut history, &hb.prompt, &ctx, heartbeat_timeout)
                    .await
                {
                    HeartbeatTurnOutcome::Completed { steps, chars } => {
                        println!(
                            "daemon heartbeat {} done ({steps} steps, {chars} chars)",
                            hb.id
                        );
                    }
                    HeartbeatTurnOutcome::Failed(e) => {
                        println!("daemon heartbeat {} error: {e}", hb.id);
                    }
                    HeartbeatTurnOutcome::TimedOut => {
                        println!(
                            "daemon heartbeat {} timed out after {:?} (continuing)",
                            hb.id, heartbeat_timeout
                        );
                    }
                }
                // Record the firing time only after the turn ran, so
                // the interval measures turn-to-turn spacing (and a
                // failing turn does not spin every tick) — and
                // persist it so a restart respects the interval.
                last_fired.insert(hb.id.clone(), now_unix());
                if let Err(e) = save_heartbeat_state(&paths, &last_fired) {
                    println!("daemon heartbeat {} state save failed: {e}", hb.id);
                }
            }
        }
        if heartbeats.is_empty() {
            println!(
                "daemon {my_pid} tick (no heartbeats configured; sessions/schedules persist in the store)"
            );
        }
        next_tick = advance_tick(next_tick, interval, tokio::time::Instant::now());
        tokio::time::sleep_until(next_tick).await;
    }
}

/// Follow the daemon log from `from_byte` until `deadline` (used by
/// `daemon attach`). Returns the new lines seen and the next offset.
/// Polling-file follow: no inotify dependency, honest on every OS.
pub fn follow_log_once(log_file: &Path, from_byte: u64) -> std::io::Result<(Vec<String>, u64)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(log_file) else {
        return Ok((Vec::new(), from_byte));
    };
    let len = file.metadata()?.len();
    if len < from_byte {
        // Log rotated/truncated under us: restart from the beginning.
        return follow_log_once(log_file, 0);
    }
    file.seek(SeekFrom::Start(from_byte))?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    let lines: Vec<String> = buf.lines().map(ToOwned::to_owned).collect();
    Ok((lines, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_paths(tag: &str) -> DaemonPaths {
        let dir = std::env::temp_dir().join(format!(
            "pc-daemon-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        DaemonPaths::new(dir)
    }

    #[test]
    fn pid_file_round_trip_and_stale_detection() {
        let paths = tmp_paths("pid");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        // No pid file: not running, not stale.
        let st = daemon_status(&paths);
        assert_eq!(st.pid, None);
        assert!(!st.alive && !st.stale);
        // Own pid: alive process, but the test binary's cmdline is
        // not a daemon — WEB-16 expects stale, not "running".
        std::fs::write(paths.pid_file(), format!("{}\n", std::process::id())).expect("write pid");
        let st = daemon_status(&paths);
        assert_eq!(st.pid, Some(std::process::id()));
        assert!(
            !st.alive && st.stale,
            "non-daemon pid must read stale (WEB-16): {st:?}"
        );
        // Implausible pid (above any sane pid_max on this host class):
        // if the host reuses it, pid_alive is the ground truth — use a
        // pid that is dead by checking a huge value through kill probe.
        let bogus = u32::MAX - 1;
        if !pid_alive(bogus) {
            std::fs::write(paths.pid_file(), format!("{bogus}\n")).expect("write bogus pid");
            let st = daemon_status(&paths);
            assert!(st.stale, "bogus pid must read stale: {st:?}");
        }
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn heartbeat_spec_parsing_is_strict() {
        let hb = parse_heartbeat_spec("daily|check goals|300").expect("spec");
        assert_eq!(hb.id, "daily");
        assert_eq!(hb.prompt, "check goals");
        assert_eq!(hb.interval_seconds, 300);
        assert!(parse_heartbeat_spec("no-pipes").is_none());
        assert!(parse_heartbeat_spec("x|y|0").is_none());
        assert!(parse_heartbeat_spec("|prompt|10").is_none());
        assert!(parse_heartbeat_spec("x||10").is_none());
        // Below the 60s minimum: rejected; at the minimum: accepted.
        assert!(parse_heartbeat_spec("fast|wake|59").is_none());
        assert!(parse_heartbeat_spec("min|wake|60").is_some());
    }

    #[test]
    fn heartbeats_round_trip_through_json_file() {
        let paths = tmp_paths("hb");
        let hbs = vec![
            DaemonHeartbeat {
                id: "a".into(),
                prompt: "wake a".into(),
                interval_seconds: 60,
            },
            DaemonHeartbeat {
                id: "b".into(),
                prompt: "wake b".into(),
                interval_seconds: 5,
            },
        ];
        save_heartbeats(&paths, &hbs).expect("save");
        let loaded = load_heartbeats(&paths).expect("load");
        // Loaded intervals are clamped to the 60s minimum.
        let mut expected = hbs.clone();
        expected[1].interval_seconds = MIN_HEARTBEAT_INTERVAL_SECS;
        assert_eq!(loaded, expected);
        assert_eq!(daemon_status(&paths).heartbeats, 2);
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn follow_log_reads_appended_lines_and_handles_truncation() {
        let paths = tmp_paths("log");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        std::fs::write(paths.log_file(), "line1\nline2\n").expect("seed log");
        let (lines, off) = follow_log_once(&paths.log_file(), 0).expect("follow");
        assert_eq!(lines, vec!["line1".to_owned(), "line2".to_owned()]);
        // Append a third line.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(paths.log_file())
                .expect("append open");
            writeln!(f, "line3").expect("append");
        }
        let (lines2, off2) = follow_log_once(&paths.log_file(), off).expect("follow2");
        assert_eq!(lines2, vec!["line3".to_owned()]);
        assert!(off2 > off);
        // Truncate: offset restarts at the beginning.
        std::fs::write(paths.log_file(), "fresh\n").expect("truncate");
        let (lines3, _) = follow_log_once(&paths.log_file(), off2).expect("follow3");
        assert_eq!(lines3, vec!["fresh".to_owned()]);
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn stop_without_daemon_is_ok_none() {
        let paths = tmp_paths("stop-none");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        // No pid file at all.
        assert_eq!(stop_daemon(&paths).expect("stop"), None);
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn pid_file_token_round_trips_and_legacy_pid_only_parses() {
        let paths = tmp_paths("tok");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        write_pid_file(&paths, 4242, Some("tok-1")).expect("write");
        assert_eq!(read_pid(&paths), Some(4242));
        assert_eq!(read_pid_token(&paths).as_deref(), Some("tok-1"));
        std::fs::write(paths.pid_file(), "777\n").expect("legacy write");
        assert_eq!(read_pid(&paths), Some(777));
        assert_eq!(read_pid_token(&paths), None);
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn corrupt_heartbeat_config_is_reported_and_tick_raster_is_fixed() {
        let paths = tmp_paths("corrupt");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        // Absent file: Ok(empty), no error.
        assert!(load_heartbeats_detailed(&paths).expect("absent").is_empty());
        // Malformed file: Err with reason (old code silently yielded None).
        std::fs::write(paths.heartbeats_file(), "{not json").expect("write corrupt");
        let err = load_heartbeats_detailed(&paths).expect_err("corrupt must be reported");
        assert!(err.contains("parse"), "{err}");
        assert!(load_heartbeats(&paths).is_none());

        // Fixed raster: on-time slot advances by exactly one interval;
        // a missed slot (now beyond it) reschedules to now + interval.
        let interval = Duration::from_secs(60);
        let t0 = tokio::time::Instant::now();
        assert_eq!(advance_tick(t0, interval, t0), t0 + interval);
        let late_now = t0 + Duration::from_secs(90);
        assert_eq!(advance_tick(t0, interval, late_now), late_now + interval);
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn pid_belongs_refuses_trivial_pids() {
        assert!(!pid_belongs_to_daemon(0, Some("tok")));
        assert!(!pid_belongs_to_daemon(1, Some("tok")));
        assert!(!pid_belongs_to_daemon(u32::MAX - 1, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_refuses_to_signal_a_pid_that_is_not_our_daemon() {
        // A recycled PID pointing at an unrelated live process
        // (`sleep`, started and owned by this test) must not be
        // signalled: stop cleans the stale file and reports None.
        let paths = tmp_paths("impostor");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        write_pid_file(&paths, child.id(), Some("bogus-token")).expect("write pid");
        let stopped = stop_daemon(&paths).expect("stop must refuse cleanly");
        assert_eq!(stopped, None, "unverified pid must not be signalled");
        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "the unrelated process must still be alive"
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    /// WEB-16: status must not report a recycled PID (live but not
    /// our daemon) as a running daemon.
    #[cfg(target_os = "linux")]
    #[test]
    fn status_treats_recycled_pid_as_stale() {
        let paths = tmp_paths("status-impostor");
        std::fs::create_dir_all(&paths.data_dir).expect("mkdir");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        write_pid_file(&paths, child.id(), Some("bogus-token")).expect("write pid");
        let st = daemon_status(&paths);
        assert_eq!(st.pid, Some(child.id()));
        assert!(
            !st.alive && st.stale,
            "recycled pid must read stale, not running: {st:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    /// Counting provider whose stream never yields (a hung turn).
    struct CountingHangingProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for CountingHangingProvider {
        fn slug(&self) -> &str {
            "counting-hanging"
        }

        fn default_model(&self) -> &str {
            "counting-hanging-model"
        }
        async fn stream(
            &self,
            _req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    /// CLI-28 (persistence half): a heartbeat fired just before a
    /// daemon restart must not fire again immediately on the next
    /// start — last-fired instants persist in the data dir.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_restart_does_not_refire_recent_heartbeat() {
        let paths = tmp_paths("restart");
        let hb = DaemonHeartbeat {
            id: "hb1".to_owned(),
            prompt: "wake up".to_owned(),
            interval_seconds: 3600,
        };
        save_heartbeats(&paths, &[hb]).expect("save heartbeats");
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        std::fs::write(
            paths.data_dir.join("daemon-heartbeat-state.json"),
            format!("{{\"hb1\":{now_unix}}}"),
        )
        .expect("seed heartbeat state");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn Provider> = Arc::new(CountingHangingProvider {
            calls: Arc::clone(&calls),
        });
        let task = tokio::spawn(run_daemon_loop(
            paths.clone(),
            Duration::from_millis(50),
            provider,
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp".to_owned(),
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        task.abort();
        let _ = task.await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a recently-fired heartbeat must not refire immediately after a restart"
        );
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    /// CLI-28: heartbeat state round-trips through its file and the
    /// due check honours a persisted last-fired instant.
    #[test]
    fn heartbeat_state_round_trips_and_due_logic_uses_it() {
        let paths = tmp_paths("state");
        // Absent file: empty state, everything due.
        assert!(load_heartbeat_state(&paths).expect("absent").is_empty());
        let mut state = std::collections::HashMap::new();
        state.insert("hb1".to_owned(), 1000_i64);
        save_heartbeat_state(&paths, &state).expect("save state");
        assert_eq!(load_heartbeat_state(&paths).expect("load"), state);
        assert!(
            !heartbeat_due(Some(1000), 300, 1200),
            "200s < 300s interval"
        );
        assert!(heartbeat_due(Some(1000), 300, 1300), "300s >= interval");
        assert!(heartbeat_due(None, 300, 1300), "never fired is due");
        // Corrupt state is reported, not silently emptied.
        std::fs::write(paths.heartbeat_state_file(), "{not json").expect("write corrupt");
        let err = load_heartbeat_state(&paths).expect_err("corrupt state");
        assert!(err.contains("parse"), "{err}");
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    /// CLI-28 (timeout half): one heartbeat turn is cut off at its
    /// bound when the provider hangs; a healthy provider completes.
    #[tokio::test]
    async fn heartbeat_turn_is_bounded_by_its_timeout() {
        let ctx = ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "hb-test".to_owned(),
        };
        let hung: Arc<dyn Provider> = Arc::new(CountingHangingProvider {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let agent = Agent::new(hung, Arc::new(ToolRegistry::new()), AgentConfig::default());
        let mut history: Vec<Message> = Vec::new();
        let started = std::time::Instant::now();
        let outcome = run_heartbeat_turn(
            &agent,
            &mut history,
            "wake",
            &ctx,
            Duration::from_millis(50),
        )
        .await;
        assert!(
            matches!(outcome, HeartbeatTurnOutcome::TimedOut),
            "hung turn must time out, got {outcome:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let awake: Arc<dyn Provider> =
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("awake"));
        let agent = Agent::new(awake, Arc::new(ToolRegistry::new()), AgentConfig::default());
        let mut history: Vec<Message> = Vec::new();
        let outcome =
            run_heartbeat_turn(&agent, &mut history, "wake", &ctx, Duration::from_secs(5)).await;
        assert!(
            matches!(outcome, HeartbeatTurnOutcome::Completed { .. }),
            "healthy turn completes, got {outcome:?}"
        );
    }

    /// WEB-17: a stalled heartbeat turn must time out so later
    /// ticks (and PID-file refreshes) keep happening. Adapted to
    /// the shared `CountingHangingProvider` fixture above (the
    /// duplicate `HangingProvider` from the WEB branch is dropped).
    #[tokio::test]
    async fn stalled_heartbeat_turn_times_out_and_ticks_continue() {
        // Env drives the per-heartbeat timeout in the loop; the
        // 1s budget keeps this test fast.
        unsafe { std::env::set_var("PRIMECORTEX_DAEMON_HEARTBEAT_TIMEOUT_SECS", "1") };
        let paths = tmp_paths("hb-timeout");
        save_heartbeats(
            &paths,
            &[DaemonHeartbeat {
                id: "hb".to_owned(),
                prompt: "wake".to_owned(),
                interval_seconds: 60,
            }],
        )
        .expect("save heartbeats");
        let provider: Arc<dyn Provider> = Arc::new(CountingHangingProvider {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let tools = Arc::new(ToolRegistry::new());
        let loop_paths = paths.clone();
        let handle = tokio::spawn(async move {
            let _ = run_daemon_loop(
                loop_paths,
                Duration::from_millis(100),
                provider,
                tools,
                AgentConfig::default(),
                ".".to_owned(),
            )
            .await;
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let first = std::fs::metadata(paths.pid_file())
            .and_then(|m| m.modified())
            .expect("pid file written");
        tokio::time::sleep(Duration::from_millis(1800)).await;
        let later = std::fs::metadata(paths.pid_file())
            .and_then(|m| m.modified())
            .expect("pid file still there");
        handle.abort();
        unsafe { std::env::remove_var("PRIMECORTEX_DAEMON_HEARTBEAT_TIMEOUT_SECS") };
        let _ = std::fs::remove_dir_all(&paths.data_dir);
        assert!(
            later > first,
            "pid file must keep refreshing after a stalled heartbeat turn times out (first={first:?} later={later:?})"
        );
    }
}
