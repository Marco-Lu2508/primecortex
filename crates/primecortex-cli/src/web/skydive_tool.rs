//! `desktop.skydive`: the agent switches live desktop control on when the
//! user asks for it in the chat, so nobody has to find a button first.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NAME: &str = "desktop.skydive";
/// Connecting may try several models one after another.
const START_TIMEOUT: Duration = Duration::from_secs(40);

static RUNNING: AtomicUsize = AtomicUsize::new(0);
static FAILURES: AtomicU64 = AtomicU64::new(0);
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

/// Held by a call while it controls the desktop.
pub(super) struct Running;

impl Running {
    pub(super) fn begin() -> Self {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A call that should control the desktop did not start.
pub(super) fn failed_to_start(error: &str) {
    if let Ok(mut last) = LAST_ERROR.lock() {
        error.clone_into(&mut last);
    }
    FAILURES.fetch_add(1, Ordering::SeqCst);
}

pub(super) fn register(registry: &mut ToolRegistry) {
    registry.register(Arc::new(SkydiveTool));
}

struct SkydiveTool;

/// Wait until control runs, or say why it does not.
async fn started(failures_before: u64, timeout: Duration) -> std::result::Result<(), String> {
    let begun = tokio::time::Instant::now();
    while begun.elapsed() < timeout {
        if RUNNING.load(Ordering::SeqCst) > 0 {
            return Ok(());
        }
        if FAILURES.load(Ordering::SeqCst) > failures_before {
            return Err(LAST_ERROR.lock().map(|e| e.clone()).unwrap_or_default());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("the app did not start it in time".to_owned())
}

#[async_trait]
impl Tool for SkydiveTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: NAME.to_owned(),
            description: "Switch on Skydive: a live call that sees the user's screen and controls \
                mouse and keyboard while they watch and talk or type. Use it when the user asks \
                for Skydive or wants to watch you control the computer live. Pass their request as \
                `task` and the call carries it out by itself; while it runs, another call of this \
                tool hands it one more task. Do not use computer.use at the same time."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "task": {
                    "type": "string",
                    "description": "What to do, complete and in the user's language. Leave it out when they only want the mode on."
                } },
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let task: String = arguments["task"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(4_000)
            .collect();
        let was_running = RUNNING.load(Ordering::SeqCst) > 0;
        let failures = FAILURES.load(Ordering::SeqCst);
        primecortex_tools::desktop_app_request(
            serde_json::json!({ "op": "skydive", "task": task }),
        )
        .await?;
        if !was_running {
            started(failures, START_TIMEOUT)
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("Skydive did not start: {e}")))?;
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "status": if was_running { "already_running" } else { "started" },
            "task_handed_over": !task.is_empty(),
            "next": "The live call does the work now. Reply with one short sentence and end your turn.",
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn it_reports_a_start_only_when_control_runs() {
        let long = Duration::from_secs(5);
        let before = FAILURES.load(Ordering::SeqCst);
        assert!(started(before, Duration::from_millis(150)).await.is_err());
        failed_to_start("no model connected");
        assert_eq!(
            started(before, long).await,
            Err("no model connected".to_owned())
        );
        // An old failure does not count for the next attempt.
        let run = Running::begin();
        assert_eq!(started(before + 1, long).await, Ok(()));
        drop(run);
        assert_eq!(RUNNING.load(Ordering::SeqCst), 0);
        assert!(SkydiveTool.definition().requires_approval);
    }
}
