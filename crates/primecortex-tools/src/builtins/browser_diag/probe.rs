//! The `primecortex doctor` browser probe: one real headless
//! launch of the discovered Chromium binary with the production
//! argv, waiting for `/json/version`, with full cleanup.

use super::capture::StderrCapture;
use super::poll::wait_for_version_diag;
use crate::builtins::browser_cdp::{chromium_argv, chromium_env, ephemeral_profile_dir, free_port};
use crate::builtins::browser_session::find_chromium_binary;
use primecortex_types::{PrimeCortexError, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// One real headless doctor launch of `binary` with the production
/// argv (`chromium_argv`: `--no-sandbox` only when running as root
/// or explicitly opted in, never added automatically), waiting up
/// to `budget` for `/json/version`. The child and the temporary
/// profile are always cleaned up. Returns the launch latency.
pub(crate) async fn probe_chromium_binary(binary: &Path, budget: Duration) -> Result<Duration> {
    let port = free_port().await?;
    let profile = ephemeral_profile_dir();
    std::fs::create_dir_all(&profile)
        .map_err(|e| PrimeCortexError::Tool(format!("doctor: create temp profile: {e}")))?;
    let binary_str = binary.to_string_lossy().into_owned();
    let argv = chromium_argv(&binary_str, port, &profile, None);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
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
                    return Err(PrimeCortexError::Tool(format!(
                        "doctor: cannot launch {}: {e}",
                        binary.display()
                    )));
                }
            }
        }
    };
    let capture = StderrCapture::attach(&mut child);
    let started = Instant::now();
    let result = wait_for_version_diag(&mut child, &capture, port, budget, "doctor").await;
    let elapsed = started.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&profile);
    result.map(|()| elapsed)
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
    /// Classified problem when discovery or the probe failed.
    pub problem: Option<String>,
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
            };
        }
    };
    let shown = path.to_string_lossy().into_owned();
    if shown.contains('/') && !path.exists() {
        return ChromiumDoctorReport {
            binary: Some(shown.clone()),
            elapsed: None,
            problem: Some(format!(
                "not found: {shown} does not exist — set PRIMECORTEX_CHROMIUM=/path/to/chromium \
                 to an existing Chromium/Chrome binary"
            )),
        };
    }
    match probe_chromium_binary(&path, Duration::from_secs(10)).await {
        Ok(elapsed) => ChromiumDoctorReport {
            binary: Some(shown),
            elapsed: Some(elapsed),
            problem: None,
        },
        Err(e) => ChromiumDoctorReport {
            binary: Some(shown),
            elapsed: None,
            // Unwrap the Tool variant so doctor prints the bare
            // classified text without the `tool error:` Display prefix.
            problem: Some(match e {
                PrimeCortexError::Tool(msg) => msg,
                other => other.to_string(),
            }),
        },
    }
}
