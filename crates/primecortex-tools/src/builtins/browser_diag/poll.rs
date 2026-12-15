//! Exit-aware waits for a launched Chromium's DevTools endpoint:
//! poll the HTTP endpoint while polling `child.try_wait()`, so a
//! browser that exits at launch fails fast (well under 2 s) with
//! diagnostics instead of after the full budget.

use super::capture::StderrCapture;
use super::classify::{exited_error, silent_error};
use crate::builtins::browser_cdp::page_ws_url;
use primecortex_types::{PrimeCortexError, Result};
use std::process::Child;
use std::time::{Duration, Instant};

/// Grace period for the reader thread to drain the pipe after the
/// child exits or is killed, so the final stderr lines land in the
/// snapshot without delaying the fast failure.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Poll `http://127.0.0.1:<port><path>` until `ready` accepts the
/// body, the budget expires, or the child exits — whichever comes
/// first. Exit is detected via `try_wait` within one poll interval
/// (well under 2 s); on timeout the child is killed and reaped
/// before the error is returned, and an already-exited child has
/// been reaped by the `try_wait` that observed it.
async fn poll_endpoint(
    child: &mut Child,
    capture: &StderrCapture,
    context: &str,
    port: u16,
    path: &str,
    budget: Duration,
    ready: &(dyn Fn(&str) -> bool + Sync),
) -> Result<String> {
    let deadline = Instant::now() + budget;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("{context}: http client: {e}")))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                capture.wait_drained(DRAIN_GRACE).await;
                return Err(exited_error(
                    context,
                    port,
                    &status.to_string(),
                    &capture.snapshot(),
                ));
            }
            Ok(None) => {}
            Err(e) => {
                return Err(PrimeCortexError::Tool(format!(
                    "{context}: cannot poll Chromium exit state: {e}"
                )));
            }
        }
        let url = format!("http://127.0.0.1:{port}{path}");
        if let Ok(resp) = client.get(&url).send().await
            && resp.status().is_success()
            && let Ok(body) = resp.text().await
            && ready(&body)
        {
            return Ok(body);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            capture.wait_drained(DRAIN_GRACE).await;
            return Err(silent_error(context, port, budget, &capture.snapshot()));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait for Chromium's `/json/list` to name a page target whose
/// debugger URL is on the exact loopback port we launched (guards
/// the free-port race). Fails fast with diagnostics when the child
/// exits; see the module docs.
pub(crate) async fn discover_page_diag(
    child: &mut Child,
    capture: &StderrCapture,
    port: u16,
    budget: Duration,
    context: &str,
) -> Result<String> {
    let prefix = format!("ws://127.0.0.1:{port}/");
    let body = poll_endpoint(
        child,
        capture,
        context,
        port,
        "/json/list",
        budget,
        &|body| {
            serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .and_then(|v| page_ws_url(&v))
                .is_some_and(|ws| ws.starts_with(&prefix))
        },
    )
    .await?;
    let list: serde_json::Value = serde_json::from_str(&body)
        .map_err(|e| PrimeCortexError::Tool(format!("{context}: invalid /json/list: {e}")))?;
    page_ws_url(&list)
        .filter(|ws| ws.starts_with(&prefix))
        .ok_or_else(|| {
            PrimeCortexError::Tool(format!(
                "{context}: /json/list had no page target on port {port}"
            ))
        })
}

/// Wait for Chromium's `/json/version` to answer (the `doctor`
/// probe). Same fast-fail and cleanup semantics as
/// [`discover_page_diag`].
pub(crate) async fn wait_for_version_diag(
    child: &mut Child,
    capture: &StderrCapture,
    port: u16,
    budget: Duration,
    context: &str,
) -> Result<()> {
    poll_endpoint(
        child,
        capture,
        context,
        port,
        "/json/version",
        budget,
        &|_| true,
    )
    .await?;
    Ok(())
}
