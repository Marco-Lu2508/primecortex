//! Run scenarios against a provider and aggregate scores.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::sync::Arc;
use std::time::Instant;

use crate::Scenario;

/// Score of one scenario run.
#[derive(Debug, Clone)]
pub struct ScenarioScore {
    /// Scenario name.
    pub name: String,
    /// Score in 0.0–1.0.
    pub score: f32,
    /// Wall-clock milliseconds for the run.
    pub millis: u128,
}

/// Aggregate eval report.
#[derive(Debug, Clone)]
pub struct BenchReport {
    /// Per-scenario scores.
    pub scores: Vec<ScenarioScore>,
    /// Mean score across scenarios.
    pub mean: f32,
}

/// Run every scenario once (sequentially; deterministic with fakes).
pub async fn run_scenarios(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    scenarios: &[Scenario],
) -> BenchReport {
    let cwd = cwd.into();
    let agent = Agent::new(provider, tools, cfg);
    let mut scores = Vec::new();
    for s in scenarios {
        let start = Instant::now();
        let ctx = ToolContext {
            cwd: cwd.clone(),
            session_id: format!("eval-{}", s.name),
        };
        let mut history: Vec<Message> = Vec::new();
        let (score, millis) = match agent.run_turn(&mut history, s.prompt.clone(), &ctx).await {
            Ok(out) => (
                s.score(&history, &out.text, &out.tools_run),
                start.elapsed().as_millis(),
            ),
            Err(_) => (0.0, start.elapsed().as_millis()),
        };
        scores.push(ScenarioScore {
            name: s.name.clone(),
            score,
            millis,
        });
    }
    let mean = if scores.is_empty() {
        0.0
    } else {
        scores.iter().map(|s| s.score).sum::<f32>() / scores.len() as f32
    };
    BenchReport { scores, mean }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;

    #[tokio::test]
    async fn builtin_text_scenario_scores_high_with_matching_fake() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let scenarios = vec![Scenario {
            name: "t".into(),
            prompt: "hi".into(),
            must_contain: vec!["ready".into()],
            must_run_tools: vec![],
            min_messages: 2,
        }];
        let report = run_scenarios(
            Arc::new(FakeProvider::text_only("Ready.")),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
            &scenarios,
        )
        .await;
        assert_eq!(report.scores.len(), 1);
        assert_eq!(report.mean, 1.0);
    }
}
