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

/// Run `goals` as successive turns of one conversation under `budget`,
/// then (only on clean completion) the optional quality `gate_command`
/// in `cwd` (`sh -c`; exit 0 = passed).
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

        match agent.run_turn(history, goal, ctx).await {
            Ok(out) => {
                turns_run += 1;
                total_tokens = total_tokens.saturating_add(out.usage.total());
                last_text.clone_from(&out.text);
                if !out.finished_cleanly {
                    stop = AutonomousStop::IncompleteTurn { turn };
                    break 'goals;
                }
                // Post-turn token/time checks: if this turn pushed us
                // over budget, stop here (the turn itself completed —
                // the stop is a limit, reported honestly).
                if let Some(max) = budget.max_tokens
                    && total_tokens >= max
                    && turn + 1 < usize::MAX
                {
                    // Only stop if there are more goals queued; the
                    // loop-top check handles the next iteration, so
                    // record nothing here.
                }
                let _ = &out;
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

    let elapsed = start.elapsed();
    let gate = if matches!(stop, AutonomousStop::Completed)
        && let Some(command) = gate_command
    {
        run_gate(&command, &ctx.cwd).await
    } else {
        GateOutcome::NotConfigured
    };

    AutonomousOutcome {
        stop,
        gate,
        turns_run,
        total_tokens,
        elapsed,
        last_text,
    }
}

/// Run the quality-gate command (`sh -c`) in `cwd`; exit 0 = passed.
async fn run_gate(command: &str, cwd: &str) -> GateOutcome {
    let output = tokio::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    match output {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&out.stderr));
            let tail: String = combined
                .chars()
                .rev()
                .take(GATE_TAIL_CHARS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if out.status.success() {
                GateOutcome::Passed {
                    command: command.to_owned(),
                    output_tail: tail,
                }
            } else {
                GateOutcome::Failed {
                    command: command.to_owned(),
                    exit_code: out.status.code(),
                    output_tail: tail,
                }
            }
        }
        Err(e) => GateOutcome::Failed {
            command: command.to_owned(),
            exit_code: None,
            output_tail: format!("gate spawn failed: {e}"),
        },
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
}
