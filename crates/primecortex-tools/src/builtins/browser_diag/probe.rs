//! The `primecortex doctor` browser probe: one real headless
//! launch of the discovered Chromium binary with the production
//! argv, waiting for `/json/version`, with full cleanup.

use super::capture::StderrCapture;
use super::classify::{classify_chromium_stderr, most_relevant_stderr_line};
#[cfg(unix)]
use super::pipe_probe::probe_pipe_version;
use super::poll::wait_for_version_diag;
use crate::builtins::browser_cdp::{chromium_env, ephemeral_profile_dir, free_port};
use crate::builtins::browser_session::find_chromium_binary;
use crate::builtins::browser_session::{
    CdpTransport, chromium_argv_for_transport, preferred_cdp_transport, prepare_pipe_launch_std,
};
use crate::builtins::proc::{configure_process_group_std, kill_tree};
use primecortex_types::{PrimeCortexError, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// One real headless doctor launch of `binary` with the production
/// argv (`chromium_argv`: `--no-sandbox` only when running as root
/// or explicitly opted in, never added automatically), waiting up
/// to `budget` for `/json/version`. The child and the temporary
/// profile are always cleaned up. Returns the launch latency.
/// Test-only wrapper: production goes through
/// [`probe_chromium_binary_diag`] to also keep the stderr snapshot.
#[cfg(test)]
pub(crate) async fn probe_chromium_binary(binary: &Path, budget: Duration) -> Result<Duration> {
    probe_chromium_binary_diag(binary, budget).await.0
}

/// [`probe_chromium_binary`] plus the captured stderr snapshot, so
/// the doctor report can derive its one-line summary (classified
/// hint + single most relevant line) without re-parsing the full
/// tool error text.
pub(crate) async fn probe_chromium_binary_diag(
    binary: &Path,
    budget: Duration,
) -> (Result<Duration>, String) {
    let kind = preferred_cdp_transport();
    let port = if kind.is_pipe() {
        0
    } else {
        match free_port().await {
            Ok(port) => port,
            Err(e) => return (Err(e), String::new()),
        }
    };
    let profile = ephemeral_profile_dir();
    if let Err(e) = std::fs::create_dir_all(&profile) {
        return (
            Err(PrimeCortexError::Tool(format!(
                "doctor: create temp profile: {e}"
            ))),
            String::new(),
        );
    }
    let binary_str = binary.to_string_lossy().into_owned();
    let argv = chromium_argv_for_transport(kind, &binary_str, port, &profile, None);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (pipe_parent, pipe_child_ends) = if kind.is_pipe() {
        match prepare_pipe_launch_std(&mut cmd) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return (Err(e), String::new());
            }
        }
    } else {
        configure_process_group_std(&mut cmd);
        (None, None)
    };
    let mut child = {
        // A binary replaced moments ago can briefly report
        // `ExecutableFileBusy` on some filesystems; retry briefly
        // instead of failing the probe on a transient.
        let mut attempt = 0;
        loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 20 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&profile);
                    return (
                        Err(PrimeCortexError::Tool(format!(
                            "doctor: cannot launch {}: {e}",
                            binary.display()
                        ))),
                        String::new(),
                    );
                }
            }
        }
    };
    drop(pipe_child_ends);
    let capture = StderrCapture::attach(&mut child);
    let started = Instant::now();
    let result = match kind {
        CdpTransport::Tcp => {
            wait_for_version_diag(&mut child, &capture, port, budget, "doctor").await
        }
        #[cfg(unix)]
        CdpTransport::Pipe => match pipe_parent {
            Some(parent) => {
                probe_pipe_version(&mut child, &capture, parent, budget, "doctor").await
            }
            None => Err(PrimeCortexError::Tool(
                "doctor: pipe transport was not prepared for this launch".into(),
            )),
        },
        #[cfg(not(unix))]
        CdpTransport::Pipe => {
            let _ = &pipe_parent;
            Err(PrimeCortexError::Tool(
                "doctor: pipe transport is unavailable on this platform".into(),
            ))
        }
    };
    let elapsed = started.elapsed();
    let snapshot = capture.snapshot();
    kill_tree(child.id() as i32);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&profile);
    (result.map(|()| elapsed), snapshot)
}

/// Outcome of the `primecortex doctor` browser check: the binary
/// that was found (if any), the successful launch latency, or the
/// classified problem text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromiumDoctorReport {
    /// Binary found by discovery, when one was found.
    pub binary: Option<String>,
    /// Launch latency when the probe succeeded.
    pub elapsed: Option<Duration>,
    /// Classified problem when discovery or the probe failed. For a
    /// launch failure this is the full tool-error text (status,
    /// hint, bounded stderr tail); `doctor` prints the short
    /// one-line summary from `hint` + `stderr_line` instead.
    pub problem: Option<String>,
    /// Classified hint for a launch failure whose stderr yielded a
    /// relevant line; together with `stderr_line` it forms the
    /// short doctor line.
    pub hint: Option<String>,
    /// Single most relevant stderr line for a launch failure
    /// (first `FATAL`/`ERROR` line, else the last non-empty,
    /// non-backtrace line); `None` when stderr had no usable line.
    pub stderr_line: Option<String>,
}

/// The `primecortex doctor` browser check: locate a Chromium
/// binary (`PRIMECORTEX_CHROMIUM` or the usual candidate names),
/// then make one real headless launch with the production argv and
/// wait up to 10 s for `/json/version`. Offline (loopback only);
/// the child and its temp profile are cleaned up.
#[must_use]
pub async fn chromium_doctor_report() -> ChromiumDoctorReport {
    let path = match find_chromium_binary() {
        Ok(path) => path,
        Err(_) => {
            return ChromiumDoctorReport {
                binary: None,
                elapsed: None,
                problem: Some(
                    "not found — set PRIMECORTEX_CHROMIUM=/path/to/chromium or install \
                     chromium / google-chrome"
                        .to_owned(),
                ),
                hint: None,
                stderr_line: None,
            };
        }
    };
    chromium_doctor_report_for(path).await
}

/// [`chromium_doctor_report`] for an explicit binary path (the
/// discovery step factored out so tests can probe a fake binary
/// directly, without process-global env).
pub(crate) async fn chromium_doctor_report_for(path: PathBuf) -> ChromiumDoctorReport {
    let shown = path.to_string_lossy().into_owned();
    if shown.contains('/') && !path.exists() {
        return ChromiumDoctorReport {
            binary: Some(shown.clone()),
            elapsed: None,
            problem: Some(format!(
                "not found: {shown} does not exist — set PRIMECORTEX_CHROMIUM=/path/to/chromium \
                 to an existing Chromium/Chrome binary"
            )),
            hint: None,
            stderr_line: None,
        };
    }
    match probe_chromium_binary_diag(&path, Duration::from_secs(10)).await {
        (Ok(elapsed), _) => ChromiumDoctorReport {
            binary: Some(shown),
            elapsed: Some(elapsed),
            problem: None,
            hint: None,
            stderr_line: None,
        },
        (Err(e), snapshot) => {
            // Unwrap the Tool variant so doctor prints the bare
            // classified text without the `tool error:` Display prefix.
            let problem = match e {
                PrimeCortexError::Tool(msg) => msg,
                other => other.to_string(),
            };
            // Short doctor summary pieces: hint + the single most
            // relevant stderr line, only when stderr yielded one;
            // otherwise both stay `None` and doctor prints `problem`.
            let (hint, stderr_line) = match most_relevant_stderr_line(&snapshot) {
                Some(line) => (Some(classify_chromium_stderr(&snapshot)), Some(line)),
                None => (None, None),
            };
            ChromiumDoctorReport {
                binary: Some(shown),
                elapsed: None,
                problem: Some(problem),
                hint,
                stderr_line,
            }
        }
    }
}
