//! Bounded autonomous mode (Hermes-style, honestly bounded).
//!
//! [`AutonomousBudget`] caps a multi-turn autonomous run by
//! - turns (user turns issued to the agent),
//! - tokens (provider-reported total tokens, prompt+completion; zero
//!   when the provider reports none — see the limit below),
//! - wall-clock time.
//!
//! The gate is a *limit*, never a success claim: exhausting the budget
//! stops the run with [`AutonomousStop::BudgetExhausted`]; it says
//! nothing about whether the work is done. Success is only ever
//! reported by an optional quality gate: after the budget-bounded
//! turns finish cleanly, `gate_command` runs (via `sh -c` in the
//! run's cwd) and exit code 0 means "gate passed". A failing/absent
//! gate is reported as such, never upgraded to success.
//!
//! Honest limits:
//! - Token accounting follows provider reporting: providers that omit
//!   usage contribute 0, so a token budget can under-count. The turn
//!   and time budgets always bind regardless.
//! - The gate runs with the operator's environment (it is an operator-
//!   supplied command, approval-equivalent); it is not sandboxed here.
//! - Autonomous turns run with whatever approver the caller attached
//!   to the agent (deny-by-default when none). `--autonomous` in the
//!   CLI does not silently approve gated tools.

use primecortex_core::Agent;
use primecortex_tools::ToolContext;
use primecortex_types::Message;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Hard limits for one autonomous run. `None` on a field = unbounded
/// for that dimension (the other dimensions still bind).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AutonomousBudget {
    /// Max user turns issued (`None` = unbounded).
    pub max_turns: Option<usize>,
    /// Max total provider-reported tokens (`None` = unbounded).
    pub max_tokens: Option<u64>,
    /// Max wall-clock duration (`None` = unbounded).
    pub max_duration: Option<Duration>,
}

impl AutonomousBudget {
    /// No limits (still stops at the first non-clean turn).
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_turns: None,
            max_tokens: None,
            max_duration: None,
        }
    }

    /// A fully bounded budget.
    #[must_use]
    pub const fn bounded(max_turns: usize, max_tokens: u64, max_duration: Duration) -> Self {
        Self {
            max_turns: Some(max_turns),
            max_tokens: Some(max_tokens),
            max_duration: Some(max_duration),
        }
    }
}

/// Why an autonomous run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutonomousStop {
    /// All requested goals were issued and the last turn finished
    /// cleanly within budget.
    Completed,
    /// A budget dimension was exhausted before all goals ran. This is
    /// a LIMIT stop, not a success or failure of the work itself.
    BudgetExhausted {
        /// Which dimension fired (`turns`, `tokens`, `time`).
        dimension: &'static str,
        /// Human-readable detail (limits + observed values).
        detail: String,
    },
    /// A turn ended without a clean stop (step budget, provider
    /// finish reason, cancellation).
    IncompleteTurn {
        /// Turn index (0-based) that did not finish cleanly.
        turn: usize,
    },
    /// A turn returned a provider/agent error.
    FailedTurn {
        /// Turn index (0-based) that errored.
        turn: usize,
        /// Error text.
        error: String,
    },
}

impl AutonomousStop {
    /// Stable machine-readable tag.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            AutonomousStop::Completed => "completed",
            AutonomousStop::BudgetExhausted { .. } => "budget_exhausted",
            AutonomousStop::IncompleteTurn { .. } => "incomplete_turn",
            AutonomousStop::FailedTurn { .. } => "failed_turn",
        }
    }
}

/// Quality-gate outcome (only produced when a gate command was given
/// AND the run completed within budget — a budget stop never runs the
/// gate, so a limit can never masquerade as a pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// No gate command was configured.
    NotConfigured,
    /// Gate exited 0.
    Passed {
        /// Gate command as run.
        command: String,
        /// Combined stdout+stderr tail (capped).
        output_tail: String,
    },
    /// Gate exited non-zero (or could not be spawned).
    Failed {
        /// Gate command as run.
        command: String,
        /// Exit code (`None` when killed by signal / spawn failed).
        exit_code: Option<i32>,
        /// Combined stdout+stderr tail (capped).
        output_tail: String,
    },
}

/// Result of one autonomous run.
#[derive(Debug, Clone)]
pub struct AutonomousOutcome {
    /// How the run stopped.
    pub stop: AutonomousStop,
    /// Quality-gate outcome (`NotConfigured` when no gate was given;
    /// never `Passed` on a budget/incomplete/failed stop).
    pub gate: GateOutcome,
    /// Turns actually issued.
    pub turns_run: usize,
    /// Accumulated provider-reported tokens (prompt+completion).
    pub total_tokens: u64,
    /// Wall-clock duration of the run.
    pub elapsed: Duration,
    /// Final assistant text of the last turn (empty when none ran).
    pub last_text: String,
}

impl AutonomousOutcome {
    /// True only for a clean, in-budget completion. Note: this does
    /// NOT mean the work is correct — only a passed quality gate
    /// (when configured) evidences that.
    #[must_use]
    pub const fn completed(&self) -> bool {
        matches!(self.stop, AutonomousStop::Completed)
    }
}

const GATE_TAIL_CHARS: usize = 4_000;

/// Default wall-clock bound for the quality-gate command.
pub const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(600);

/// Run `goals` as successive turns of one conversation under `budget`,
/// then (only on clean completion) the optional quality `gate_command`
/// in `cwd` (`sh -c`; exit 0 = passed). The gate is bounded by the
/// *remaining* time budget (CLI-13), never by the fixed default alone.
pub async fn run_autonomous(
    agent: &Agent,
    history: &mut Vec<Message>,
    goals: Vec<String>,
    ctx: &ToolContext,
    budget: AutonomousBudget,
    gate_command: Option<String>,
) -> AutonomousOutcome {
    let start = Instant::now();
    let mut total_tokens: u64 = 0;
    let mut turns_run = 0usize;
    let mut last_text = String::new();
    let mut stop = AutonomousStop::Completed;

    'goals: for (turn, goal) in goals.into_iter().enumerate() {
        // Budget checks happen BEFORE issuing the turn, so an exhausted
        // budget never starts a turn it cannot account for.
        if let Some(max) = budget.max_turns
            && turn >= max
        {
            stop = AutonomousStop::BudgetExhausted {
                dimension: "turns",
                detail: format!("turn budget {max} exhausted after {turns_run} turns"),
            };
            break;
        }
        if let Some(max) = budget.max_tokens
            && total_tokens >= max
        {
            stop = AutonomousStop::BudgetExhausted {
                dimension: "tokens",
                detail: format!("token budget {max} exhausted at {total_tokens} reported tokens"),
            };
            break;
        }
        if let Some(max) = budget.max_duration
            && start.elapsed() >= max
        {
            stop = AutonomousStop::BudgetExhausted {
                dimension: "time",
                detail: format!(
                    "time budget {}s exhausted after {}s",
                    max.as_secs(),
                    start.elapsed().as_secs()
                ),
            };
            break;
        }

        // One turn on the caller's agent (the caller-owned-agent
        // seam stays), bounded by the *remaining* time budget: a
        // turn that outlives the budget is cut off and reported as
        // a time limit stop, never left to hang the whole run. The
        // race itself lives in the shared child-turn substrate.
        let remaining = budget
            .max_duration
            .map(|max| max.saturating_sub(start.elapsed()));
        let turn_result = crate::delegation::spawn_child_turn_on(
            agent,
            history,
            goal,
            ctx,
            CancellationToken::new(),
            remaining,
        )
        .await;
        let turn_result = match turn_result {
            crate::delegation::ChildTurnResult::Finished(result) => result,
            crate::delegation::ChildTurnResult::TimedOut(_) => {
                stop = AutonomousStop::BudgetExhausted {
                    dimension: "time",
                    detail: format!(
                        "time budget {}s exhausted during turn {} (turn timed out)",
                        budget.max_duration.map_or(0, |max| max.as_secs()),
                        turn
                    ),
                };
                break 'goals;
            }
        };
        match turn_result {
            Ok(out) => {
                turns_run += 1;
                total_tokens = total_tokens.saturating_add(out.usage.total());
                last_text.clone_from(&out.text);
                if !out.finished_cleanly {
                    stop = AutonomousStop::IncompleteTurn { turn };
                    break 'goals;
                }
                // Post-turn budget checks: a turn that pushed tokens
                // or time over budget stops the run here as a limit —
                // even on the last goal. An exhausted budget is never
                // reported as completion (and never runs the gate).
                if let Some(max) = budget.max_tokens
                    && total_tokens >= max
                {
                    stop = AutonomousStop::BudgetExhausted {
                        dimension: "tokens",
                        detail: format!(
                            "token budget {max} exhausted at {total_tokens} reported tokens"
                        ),
                    };
                    break 'goals;
                }
                if let Some(max) = budget.max_duration
                    && start.elapsed() >= max
                {
                    stop = AutonomousStop::BudgetExhausted {
                        dimension: "time",
                        detail: format!(
                            "time budget {}s exhausted after {}s",
                            max.as_secs(),
                            start.elapsed().as_secs()
                        ),
                    };
                    break 'goals;
                }
            }
            Err(e) => {
                stop = AutonomousStop::FailedTurn {
                    turn,
                    error: e.to_string(),
                };
                break;
            }
        }
    }

    // CLI-13: the gate is bounded by the caller's remaining time
    // budget, not only by the fixed 600 s default. No remaining time
    // means the budget stop fires here instead of the gate running
    // past the stated `--max-seconds`.
    let gate = if matches!(stop, AutonomousStop::Completed)
        && let Some(command) = gate_command
    {
        let remaining = budget
            .max_duration
            .map(|max| max.saturating_sub(start.elapsed()));
        if remaining == Some(Duration::ZERO) {
            stop = AutonomousStop::BudgetExhausted {
                dimension: "time",
                detail: format!(
                    "time budget {}s exhausted before the quality gate could run",
                    budget.max_duration.map_or(0, |max| max.as_secs())
                ),
            };
            GateOutcome::NotConfigured
        } else {
            let timeout =
                remaining.map_or(DEFAULT_GATE_TIMEOUT, |left| left.min(DEFAULT_GATE_TIMEOUT));
            run_gate(&command, &ctx.cwd, timeout).await
        }
    } else {
        GateOutcome::NotConfigured
    };
    // Elapsed is measured after the gate so it covers the whole run
    // (previously it stopped at the last turn, hiding gate time).
    let elapsed = start.elapsed();

    AutonomousOutcome {
        stop,
        gate,
        turns_run,
        total_tokens,
        elapsed,
        last_text,
    }
}

/// Run the quality-gate command (`sh -c`) in `cwd`, bounded by
/// `timeout`; exit 0 = passed. On timeout the child is killed
/// (`kill_on_drop`) and the outcome is an honest `Failed`.
async fn run_gate(command: &str, cwd: &str, timeout: Duration) -> GateOutcome {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", command])
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return GateOutcome::Failed {
                command: command.to_owned(),
                exit_code: None,
                output_tail: format!("gate spawn failed: {e}"),
            };
        }
    };
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return GateOutcome::Failed {
                command: command.to_owned(),
                exit_code: None,
                output_tail: format!("gate spawn failed: {e}"),
            };
        }
        Err(_) => {
            return GateOutcome::Failed {
                command: command.to_owned(),
                exit_code: None,
                output_tail: format!("gate timed out after {timeout:?}"),
            };
        }
    };
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    let tail: String = combined
        .chars()
        .rev()
        .take(GATE_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if output.status.success() {
        GateOutcome::Passed {
            command: command.to_owned(),
            output_tail: tail,
        }
    } else {
        GateOutcome::Failed {
            command: command.to_owned(),
            exit_code: output.status.code(),
            output_tail: tail,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::Agent;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::ToolRegistry;

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "auto-test".to_owned(),
        }
    }

    fn fake_agent() -> Agent {
        Agent::new(
            std::sync::Arc::new(FakeProvider::text_only("done")),
            std::sync::Arc::new(ToolRegistry::new()),
            primecortex_core::AgentConfig::default(),
        )
    }

    #[tokio::test]
    async fn completes_all_goals_without_gate() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["one".into(), "two".into()],
            &ctx(),
            AutonomousBudget::unbounded(),
            None,
        )
        .await;
        assert!(out.completed(), "got: {:?}", out.stop);
        assert_eq!(out.turns_run, 2);
        assert_eq!(out.last_text, "done");
        assert_eq!(out.gate, GateOutcome::NotConfigured);
        assert_eq!(history.len(), 4);
    }

    #[tokio::test]
    async fn turn_budget_stops_as_limit_not_success() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["one".into(), "two".into(), "three".into()],
            &ctx(),
            AutonomousBudget {
                max_turns: Some(2),
                ..AutonomousBudget::unbounded()
            },
            Some("true".into()),
        )
        .await;
        assert!(!out.completed());
        assert_eq!(out.stop.kind(), "budget_exhausted");
        assert_eq!(out.turns_run, 2);
        // A budget stop never runs the gate: a limit is not a pass.
        assert_eq!(out.gate, GateOutcome::NotConfigured);
    }

    #[tokio::test]
    async fn zero_turn_budget_runs_nothing() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["one".into()],
            &ctx(),
            AutonomousBudget {
                max_turns: Some(0),
                ..AutonomousBudget::unbounded()
            },
            None,
        )
        .await;
        assert_eq!(out.stop.kind(), "budget_exhausted");
        assert_eq!(out.turns_run, 0);
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn time_budget_zero_stops_before_first_turn() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["one".into()],
            &ctx(),
            AutonomousBudget {
                max_duration: Some(Duration::ZERO),
                ..AutonomousBudget::unbounded()
            },
            None,
        )
        .await;
        assert_eq!(out.stop.kind(), "budget_exhausted");
        assert_eq!(out.turns_run, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_pass_and_fail_are_reported_honestly() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let passed = run_autonomous(
            &agent,
            &mut history,
            vec!["go".into()],
            &ctx(),
            AutonomousBudget::unbounded(),
            Some("printf gate-ok; exit 0".into()),
        )
        .await;
        assert!(matches!(passed.gate, GateOutcome::Passed { .. }));
        if let GateOutcome::Passed { output_tail, .. } = &passed.gate {
            assert!(output_tail.contains("gate-ok"));
        }

        let mut history2 = Vec::new();
        let failed = run_autonomous(
            &agent,
            &mut history2,
            vec!["go".into()],
            &ctx(),
            AutonomousBudget::unbounded(),
            Some("printf gate-bad; exit 3".into()),
        )
        .await;
        match &failed.gate {
            GateOutcome::Failed {
                exit_code,
                output_tail,
                ..
            } => {
                assert_eq!(*exit_code, Some(3));
                assert!(output_tail.contains("gate-bad"));
            }
            other => panic!("expected Failed gate, got {other:?}"),
        }
        // Completion without a passing gate is still just "completed":
        // the gate verdict stays separate and honest.
        assert!(failed.completed());
    }

    /// CLI-13: the quality gate is bounded by the caller's remaining
    /// `--max-seconds` budget, not only by the fixed 600 s default.
    /// A 1 s budget with a `sleep 10` gate must finish near the budget
    /// (gate timed out), never sail past it to a pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn gate_is_bounded_by_remaining_time_budget() {
        let agent = fake_agent();
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["go".into()],
            &ctx(),
            AutonomousBudget {
                max_turns: None,
                max_tokens: None,
                max_duration: Some(Duration::from_secs(1)),
            },
            Some("sleep 10; echo late".into()),
        )
        .await;
        assert!(
            out.elapsed < Duration::from_secs(3),
            "gate must not exceed the remaining budget (elapsed {:?}, gate {:?})",
            out.elapsed,
            out.gate
        );
        assert!(
            !matches!(out.gate, GateOutcome::Passed { .. }),
            "an over-budget gate can never pass: {:?}",
            out.gate
        );
    }

    /// Provider reporting a fixed token usage per turn.
    struct UsageProvider {
        total_per_turn: u64,
    }

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for UsageProvider {
        fn slug(&self) -> &str {
            "usage-fake"
        }
        fn default_model(&self) -> &str {
            "usage-fake-model"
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
            use primecortex_provider::ProviderEvent;
            let half = self.total_per_turn / 2;
            let events = vec![
                Ok(ProviderEvent::TextDelta("usage done".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(u32::try_from(half).expect("fits u32")),
                    completion_tokens: Some(
                        u32::try_from(self.total_per_turn - half).expect("fits u32"),
                    ),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn usage_agent(total_per_turn: u64) -> Agent {
        Agent::new(
            std::sync::Arc::new(UsageProvider { total_per_turn }),
            std::sync::Arc::new(ToolRegistry::new()),
            primecortex_core::AgentConfig::default(),
        )
    }

    #[tokio::test]
    async fn token_budget_exhausted_by_last_turn_is_limit_not_success() {
        // One goal, 80 tokens reported, budget 50: the post-turn
        // check must stop as budget_exhausted (old code reported
        // Completed and even ran the gate).
        let agent = usage_agent(80);
        let mut history = Vec::new();
        let out = run_autonomous(
            &agent,
            &mut history,
            vec!["only goal".into()],
            &ctx(),
            AutonomousBudget {
                max_tokens: Some(50),
                ..AutonomousBudget::unbounded()
            },
            Some("true".into()),
        )
        .await;
        assert!(!out.completed(), "got: {:?}", out.stop);
        assert_eq!(out.stop.kind(), "budget_exhausted");
        assert_eq!(out.turns_run, 1);
        assert_eq!(
            out.gate,
            GateOutcome::NotConfigured,
            "budget stop must never run the gate"
        );
    }

    #[tokio::test]
    async fn turn_is_cut_off_by_remaining_time_budget() {
        use primecortex_provider::ProviderEvent;

        struct Hanging;
        #[async_trait::async_trait]
        impl primecortex_provider::Provider for Hanging {
            fn slug(&self) -> &str {
                "hanging"
            }
            fn default_model(&self) -> &str {
                "hanging-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let agent = Agent::new(
            std::sync::Arc::new(Hanging),
            std::sync::Arc::new(ToolRegistry::new()),
            primecortex_core::AgentConfig::default(),
        );
        let mut history = Vec::new();
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            run_autonomous(
                &agent,
                &mut history,
                vec!["hang".into()],
                &ctx(),
                AutonomousBudget {
                    max_duration: Some(Duration::from_millis(50)),
                    ..AutonomousBudget::unbounded()
                },
                None,
            ),
        )
        .await
        .expect("run must return at the time budget, not hang");
        assert_eq!(out.stop.kind(), "budget_exhausted");
        assert_eq!(out.turns_run, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_command_is_bounded_by_timeout() {
        let started = Instant::now();
        let outcome = run_gate("sleep 2; echo late", "/tmp", Duration::from_millis(50)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        match outcome {
            GateOutcome::Failed {
                exit_code,
                output_tail,
                ..
            } => {
                assert_eq!(exit_code, None);
                assert!(output_tail.contains("timed out"), "{output_tail}");
            }
            other => panic!("expected timed-out Failed gate, got {other:?}"),
        }
    }
}
