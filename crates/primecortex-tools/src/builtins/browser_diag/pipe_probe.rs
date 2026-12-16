//! Doctor probe over the CDP pipe transport (B6): the
//! `Browser.getVersion` handshake counterpart of the TCP
//! `/json/version` wait in `poll.rs`, with the same exit-aware,
//! stderr-classified failure contract.
#![cfg(unix)]

use super::capture::StderrCapture;
use super::classify::classify_chromium_stderr;
use primecortex_types::{PrimeCortexError, Result};
use std::time::{Duration, Instant};

/// Last-lines stderr tail for pipe-probe errors (bounded).
#[cfg(unix)]
fn pipe_stderr_tail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    if lines.is_empty() {
        "(none)".to_owned()
    } else {
        lines[lines.len().saturating_sub(8)..].join("\n")
    }
}

/// Poll `child` for an exit status for at most `grace` (10 ms steps).
async fn exit_status_within(
    child: &mut std::process::Child,
    grace: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Pipe-transport doctor wait: send `Browser.getVersion` over fd 3
/// and await its id-1 result on fd 4, polling the child's exit
/// state so a dead-at-launch browser fails fast with the classified
/// stderr hint (same contract as the TCP `/json/version` wait).
#[cfg(unix)]
pub(crate) async fn probe_pipe_version(
    child: &mut std::process::Child,
    capture: &StderrCapture,
    mut parent: crate::builtins::browser_session::PipeParent,
    budget: Duration,
    context: &str,
) -> Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let request = "{\"id\":1,\"method\":\"Browser.getVersion\",\"params\":{}}\u{0}";
    // A dead-at-launch browser may already have closed its read end
    // (broken pipe on write); the loop below classifies that via the
    // exit poll / EOF with the stderr hint, so the write error is
    // not returned bare here.
    let _ = parent.write.write_all(request.as_bytes()).await;
    let deadline = Instant::now() + budget;
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                capture.wait_drained(Duration::from_millis(500)).await;
                let stderr = capture.snapshot();
                return Err(PrimeCortexError::Tool(format!(
                    "{context}: Chromium exited ({status}) before answering over the \
                     debugging pipe. Hint: {} Stderr tail: {}",
                    classify_chromium_stderr(&stderr),
                    pipe_stderr_tail(&stderr),
                )));
            }
            Ok(None) => {}
            Err(e) => {
                return Err(PrimeCortexError::Tool(format!(
                    "{context}: cannot poll Chromium exit state: {e}"
                )));
            }
        }
        match tokio::time::timeout(Duration::from_millis(100), parent.read.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                capture.wait_drained(Duration::from_millis(500)).await;
                let stderr = capture.snapshot();
                // EOF with a dead child is the exited case (same
                // classified shape as the TCP wait), not a bare
                // closed-pipe error. The exit status can lag the EOF
                // by a moment (fds close before the child is
                // reapable), so poll it briefly before classifying.
                if let Some(status) = exit_status_within(child, Duration::from_millis(1000)).await {
                    return Err(PrimeCortexError::Tool(format!(
                        "{context}: Chromium exited ({status}) before answering over the \
                         debugging pipe. Hint: {} Stderr tail: {}",
                        classify_chromium_stderr(&stderr),
                        pipe_stderr_tail(&stderr),
                    )));
                }
                return Err(PrimeCortexError::Tool(format!(
                    "{context}: Chromium closed the debugging pipe without answering \
                     `Browser.getVersion`. Hint: {} Stderr tail: {}",
                    classify_chromium_stderr(&stderr),
                    pipe_stderr_tail(&stderr),
                )));
            }
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Ok(text) = std::str::from_utf8(&buf) {
                    for chunk in text.split('\0') {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(chunk)
                            && v.get("id").and_then(|i| i.as_u64()) == Some(1)
                            && v.get("result").is_some()
                        {
                            return Ok(());
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                return Err(PrimeCortexError::Tool(format!("{context}: pipe read: {e}")));
            }
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            capture.wait_drained(Duration::from_millis(500)).await;
            let stderr = capture.snapshot();
            return Err(PrimeCortexError::Tool(format!(
                "{context}: Chromium still running, debugging pipe silent after \
                 {budget:?}. Hint: {} Stderr tail: {}",
                classify_chromium_stderr(&stderr),
                pipe_stderr_tail(&stderr),
            )));
        }
    }
}
