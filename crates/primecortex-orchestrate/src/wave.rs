//! Parallel child-task waves.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::sync::Arc;

/// One independent child goal.
#[derive(Debug, Clone)]
pub struct ChildTask {
    /// Stable label for this child (for UI tabs / logs).
    pub label: String,
    /// The goal prompt handed to the child agent.
    pub goal: String,
}

/// Outcome of one child task.
#[derive(Debug, Clone)]
pub struct ChildOutcome {
    /// Label copied from the task.
    pub label: String,
    /// Final assistant text, or an error description.
    pub summary: String,
    /// Whether the child finished cleanly.
    pub ok: bool,
}

/// Run all tasks concurrently, each with its own [`Agent`] instance built
/// from the same provider/registry/config. Results preserve input order.
pub async fn run_wave(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    tasks: Vec<ChildTask>,
) -> Vec<ChildOutcome> {
    let cwd = cwd.into();
    let mut handles = Vec::new();
    for task in tasks {
        let provider = Arc::clone(&provider);
        let tools = Arc::clone(&tools);
        let cfg = cfg.clone();
        let cwd = cwd.clone();
        handles.push(tokio::spawn(async move {
            let label = task.label.clone();
            let agent = Agent::new(provider, tools, cfg);
            let ctx = ToolContext {
                cwd,
                session_id: label.clone(),
            };
            let mut history: Vec<Message> = Vec::new();
            match agent.run_turn(&mut history, task.goal, &ctx).await {
                Ok(out) => ChildOutcome {
                    label,
                    summary: out.text,
                    ok: out.finished_cleanly,
                },
                Err(e) => ChildOutcome {
                    label,
                    summary: format!("error: {e}"),
                    ok: false,
                },
            }
        }));
    }
    let mut out = Vec::new();
    for h in handles {
        match h.await {
            Ok(o) => out.push(o),
            Err(e) => out.push(ChildOutcome {
                label: "child".to_owned(),
                summary: format!("child task panicked: {e}"),
                ok: false,
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn wave_runs_children_concurrently() {
        let mut reg = ToolRegistry::new();
        let _ = &mut reg;
        let out = run_wave(
            Arc::new(FakeProvider::text_only("child done")),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
            vec![
                ChildTask {
                    label: "a".into(),
                    goal: "do a".into(),
                },
                ChildTask {
                    label: "b".into(),
                    goal: "do b".into(),
                },
            ],
        )
        .await;
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|o| o.ok));
        assert_eq!(out[0].label, "a");
    }
}
