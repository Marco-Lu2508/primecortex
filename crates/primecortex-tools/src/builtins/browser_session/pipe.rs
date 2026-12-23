//! CDP pipe transport for launched Chromium (B6) and the TCP
//! fallback switch.
//!
//! Launched browsers default to `--remote-debugging-pipe`: CDP runs
//! over inherited file descriptors 3 (parent writes, browser reads)
//! and 4 (browser writes, parent reads) as NUL-delimited JSON. There
//! is no listening debugging port, so no other local process can
//! drive the browser (or its persistent profile) — the fd pair is
//! only inheritable by the child we spawn. The parent ends are
//! `socketpair` ends dup2'ed to 3/4 in the child's `pre_exec`; the
//! browser only uses read/write syscalls on them.
//!
//! TCP stays available as an explicit operator opt-in and as the
//! attach-mode transport (connecting to an already-running browser
//! by ws URL — see `plant_fake_session`/target attach): set
//! `PRIMECORTEX_BROWSER_CDP_TRANSPORT=tcp` (the runtime-switchable
//! fallback the real-Chromium validation uses if a build rejects
//! the pipe). On non-Unix platforms the pipe is unavailable and TCP
//! is always used (documented in `docs/BROWSER.md`).
//!
//! Pipe sessions are browser-level connections: page commands ride
//! a flattened session (`Target.attachToTarget` with `flatten`),
//! tracked on [`CdpConn::session_id`]. Tab operations use CDP
//! `Target.*` calls (see `view.rs`/`tabs.rs`); the HTTP
//! `/json/list`-style endpoints only exist in TCP mode, and OOPIF
//! iframe scans (which connect per-target over ws) degrade to
//! "no frames found" under the pipe.
use super::*;

#[cfg(unix)]
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Env switch for the CDP transport of launched browsers:
/// `tcp` opts into the loopback debugging port; `pipe` (default on
/// Unix) and any other/unset value use the pipe there.
pub(crate) const CDP_TRANSPORT_ENV: &str = "PRIMECORTEX_BROWSER_CDP_TRANSPORT";

/// CDP transport for a launched Chromium (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CdpTransport {
    /// `--remote-debugging-pipe` over fds 3/4 (Unix default).
    #[cfg_attr(not(unix), allow(dead_code))]
    Pipe,
    /// Loopback WebSocket on `--remote-debugging-port` (explicit
    /// opt-in; attach mode; non-Unix).
    Tcp,
}

impl CdpTransport {
    /// Whether this is the pipe transport.
    #[must_use]
    pub(crate) const fn is_pipe(self) -> bool {
        matches!(self, Self::Pipe)
    }
}

#[cfg(unix)]
const fn pipe_default() -> CdpTransport {
    CdpTransport::Pipe
}

#[cfg(not(unix))]
const fn pipe_default() -> CdpTransport {
    CdpTransport::Tcp
}

/// Parse a `PRIMECORTEX_BROWSER_CDP_TRANSPORT` value: only an
/// explicit `tcp` (trimmed, case-insensitive) selects TCP; `pipe`,
/// unset and unknown values take the platform default (pipe on
/// Unix, TCP elsewhere). Pure for testing.
#[must_use]
pub(crate) fn cdp_transport_from_value(value: Option<&str>) -> CdpTransport {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("tcp") => CdpTransport::Tcp,
        _ => pipe_default(),
    }
}

/// Preferred CDP transport from the operator env switch.
#[must_use]
pub(crate) fn preferred_cdp_transport() -> CdpTransport {
    cdp_transport_from_value(std::env::var(CDP_TRANSPORT_ENV).ok().as_deref())
}

/// Chromium argv for `kind` (`port` used only by the TCP variant).
pub(crate) fn chromium_argv_for_transport(
    kind: CdpTransport,
    binary: &str,
    port: u16,
    profile_dir: &std::path::Path,
    proxy: Option<std::net::SocketAddr>,
) -> Vec<String> {
    match kind {
        CdpTransport::Tcp => chromium_argv(binary, port, profile_dir, proxy),
        CdpTransport::Pipe => chromium_argv_pipe(binary, profile_dir, proxy),
    }
}

/// Parent ends of a pipe transport (`read` = browser-to-parent,
/// `write` = parent-to-browser). Unit type off-Unix.
#[cfg(unix)]
pub(crate) struct PipeParent {
    pub(crate) read: tokio::net::UnixStream,
    pub(crate) write: tokio::net::UnixStream,
}

/// Off-Unix placeholder (no pipe transport); deliberately not `Copy`
/// so the shared `drop(..)` call sites stay meaningful on every target.
#[cfg(not(unix))]
#[derive(Debug)]
pub(crate) struct PipeParent;

/// Child ends held by the parent only until spawn (then dropped so
/// EOF propagates when the browser exits). Unit type off-Unix.
#[cfg(unix)]
pub(crate) struct PipeChildEnds {
    to_browser: std::os::unix::net::UnixStream,
    from_browser: std::os::unix::net::UnixStream,
}

/// Off-Unix placeholder (no pipe transport); deliberately not `Copy`.
#[cfg(not(unix))]
#[derive(Debug)]
pub(crate) struct PipeChildEnds;

#[cfg(unix)]
fn make_pipe_pairs() -> Result<(PipeParent, PipeChildEnds)> {
    let map_err = |e: std::io::Error| {
        PrimeCortexError::Tool(format!("browser pipe transport: socketpair: {e}"))
    };
    let (write_std, to_browser) = std::os::unix::net::UnixStream::pair().map_err(map_err)?;
    let (read_std, from_browser) = std::os::unix::net::UnixStream::pair().map_err(map_err)?;
    for stream in [&read_std, &write_std] {
        stream
            .set_nonblocking(true)
            .map_err(|e| PrimeCortexError::Tool(format!("browser pipe transport: {e}")))?;
    }
    let read = tokio::net::UnixStream::from_std(read_std)
        .map_err(|e| PrimeCortexError::Tool(format!("browser pipe transport: {e}")))?;
    let write = tokio::net::UnixStream::from_std(write_std)
        .map_err(|e| PrimeCortexError::Tool(format!("browser pipe transport: {e}")))?;
    Ok((
        PipeParent { read, write },
        PipeChildEnds {
            to_browser,
            from_browser,
        },
    ))
}

/// Dup the child ends to fds 3/4 (via temp fds 90/91 so a source fd
/// equal to the other target cannot be clobbered first). Called
/// only from the forked child's `pre_exec`.
#[cfg(unix)]
fn dup_to_pipe_fds(fd3: i32, fd4: i32) -> std::io::Result<()> {
    unsafe extern "C" {
        fn dup2(oldfd: i32, newfd: i32) -> i32;
    }
    // SAFETY: runs in the single-threaded pre-exec child between
    // fork and exec; dup2 on our own fds only, no Rust state touched.
    unsafe {
        if dup2(fd3, 90) < 0 || dup2(fd4, 91) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if dup2(90, 3) < 0 || dup2(91, 4) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Install the single `pre_exec` for a pipe launch: dup fds 3/4
/// and put the child in its own process group (the same group
/// setup `configure_process_group` installs for TCP launches).
#[cfg(unix)]
fn install_pipe_fds(cmd: &mut std::process::Command, fd3: i32, fd4: i32) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY (pipe fds + process group): the closure runs in the
    // forked child before exec, single-threaded; it only calls
    // dup2/setpgid (async-signal-safe) on fds owned by this spawn.
    // dup2 clears cloexec on targets 3/4, so they survive exec
    // while every other inherited fd closes.
    unsafe {
        cmd.pre_exec(move || {
            dup_to_pipe_fds(fd3, fd4)?;
            if crate::builtins::proc::setpgid_self() != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Prepare a launch command for the pipe transport; returns the
/// parent ends and the child ends to drop right after spawn.
/// Off-Unix this is a no-op (the pipe cannot exist there). All
/// launch sites spawn `std` children (the doctor probe included),
/// so one std-command preparation serves every caller.
pub(crate) fn prepare_pipe_launch_std(
    cmd: &mut std::process::Command,
) -> Result<(Option<PipeParent>, Option<PipeChildEnds>)> {
    #[cfg(unix)]
    {
        let (parent, child) = make_pipe_pairs()?;
        use std::os::unix::io::AsRawFd as _;
        install_pipe_fds(
            cmd,
            child.to_browser.as_raw_fd(),
            child.from_browser.as_raw_fd(),
        );
        Ok((Some(parent), Some(child)))
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
        Ok((None, None))
    }
}

/// Split a byte stream into NUL-delimited JSON messages.
#[cfg(unix)]
fn nul_split_stream(
    read: tokio::net::UnixStream,
) -> impl StreamExt<Item = String> + Send + 'static {
    futures::stream::unfold((read, Vec::<u8>::new()), |(r, mut buf)| async move {
        let mut read = r;
        loop {
            if let Some(pos) = buf.iter().position(|b| *b == 0) {
                let mut chunk: Vec<u8> = buf.drain(..=pos).collect();
                chunk.pop();
                let text = String::from_utf8_lossy(&chunk).into_owned();
                return Some((text, (read, buf)));
            }
            let mut tmp = [0u8; 8192];
            match read.read(&mut tmp).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
    })
}

#[cfg(unix)]
impl CdpConn {
    /// Spawn a CDP connection over a pipe transport's parent ends.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_pipe(
        read: tokio::net::UnixStream,
        write: tokio::net::UnixStream,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
        policy: super::fetch_policy::FetchPolicy,
    ) -> Arc<Self> {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let mut write_end = write;
        let write_task = tokio::spawn(async move {
            while let Some(txt) = out_rx.recv().await {
                if write_end.write_all(txt.as_bytes()).await.is_err()
                    || write_end.write_all(&[0]).await.is_err()
                {
                    break;
                }
            }
        });
        Self::spawn_stream(
            out_tx,
            write_task,
            nul_split_stream(read),
            frame_tx,
            meta_tx,
            diagnostics,
            allow_private_fetch,
            private_allowlist,
            policy,
        )
    }
}

#[cfg(test)]
#[path = "pipe_tests.rs"]
mod tests;
