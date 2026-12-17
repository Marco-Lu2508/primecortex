//! Global flag parsing (`Flags`/`parse_flags`) and flag-derived helpers
//! shared by every subcommand.

use super::*;

/// Pre-dispatch gate re-exported for `main` (`cli::flags::pre_dispatch`).
pub(crate) use super::flags_strict::pre_dispatch;

// ---------------------------------------------------------------------------
// Tiny flag parsing (no clap: prompt text must allow arbitrary words)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
/// All parsed invocation flags, grouped by owning command area
/// (C17): common / agent / web / bench / schedule / per-command.
pub(crate) struct Flags {
    pub(crate) common: CommonFlags,
    pub(crate) agent: AgentFlags,
    pub(crate) web: WebFlags,
    pub(crate) bench: BenchFlags,
    pub(crate) schedule: ScheduleFlags,
    pub(crate) cmd: CommandFlags,
}

pub(crate) fn parse_flags(args: &[String]) -> anyhow::Result<Flags> {
    cli_parse_or_exit2(args)
}

/// Strict parse with process exit code 2 on any invalid invocation.
///
/// Every direct caller in `commands/*` gets spec-compliant exit
/// codes (C12) without changing their `?` plumbing: invalid numeric
/// values, missing flag values and unknown flags print
/// `error: <flag-named message>` to stderr and exit 2, matching the
/// usage-error convention already used across the commands.
pub(crate) fn cli_parse_or_exit2(args: &[String]) -> anyhow::Result<Flags> {
    match parse_flags_inner(args) {
        Ok(flags) => Ok(flags),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn parse_flags_inner(args: &[String]) -> anyhow::Result<Flags> {
    super::flags_strict::validate_flag_values(args)?;
    let mut flags = Flags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let mut take_value = |name: &str, flags: &mut Flags| -> anyhow::Result<String> {
            let _ = name;
            let _ = flags;
            anyhow::bail!("flag {arg} requires a value")
        };
        match arg.as_str() {
            "--cwd" => {
                i += 1;
                flags.common.cwd = Some(args.get(i).cloned().unwrap_or_default());
                let _ = &mut take_value;
            }
            "--model" => {
                i += 1;
                flags.common.model = args.get(i).cloned();
            }
            "--reasoning" => {
                i += 1;
                flags.agent.reasoning = args.get(i).cloned();
            }
            "--data-dir" => {
                i += 1;
                flags.common.data_dir = args.get(i).map(PathBuf::from);
            }
            "--format" => {
                i += 1;
                flags.common.format = args.get(i).cloned();
            }
            "--at" => {
                i += 1;
                flags.cmd.at = args.get(i).and_then(|v| v.parse().ok());
            }
            "--limit" => {
                i += 1;
                flags.cmd.limit = args.get(i).and_then(|v| v.parse().ok());
            }
            "--provider" => {
                i += 1;
                flags.common.provider = args.get(i).cloned();
            }
            "--kind" => {
                i += 1;
                flags.cmd.kind = args.get(i).cloned();
            }
            "--score" | "--eval-score" => {
                i += 1;
                flags.cmd.score = args.get(i).and_then(|v| v.parse().ok());
            }
            "--acp" => flags.common.acp = true,
            "--help" | "-h" => flags.common.help = true,
            "--allow-any-sender" => flags.web.allow_any_sender = true,
            "--i-understand-remote-exec" => flags.web.i_understand_remote_exec = true,
            "--insecure-no-auth" => flags.web.insecure_no_auth = true,
            "--interval" => {
                i += 1;
                flags.schedule.interval = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-concurrent" => {
                i += 1;
                flags.schedule.max_concurrent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--catch-up" => {
                i += 1;
                flags.schedule.catch_up = args.get(i).cloned();
            }
            "--role" => {
                i += 1;
                flags.common.role = args.get(i).cloned();
            }
            "--port" => {
                i += 1;
                flags.web.port = args.get(i).and_then(|v| v.parse().ok());
            }
            "--host" => {
                i += 1;
                flags.web.host = args.get(i).cloned();
            }
            "--out" => {
                i += 1;
                flags.cmd.out = args.get(i).cloned();
            }
            "--self-refine" => {
                i += 1;
                flags.agent.self_refine = args.get(i).and_then(|v| v.parse().ok());
            }
            "--episodes" => {
                i += 1;
                flags.agent.episodes = args.get(i).cloned();
            }
            "--episodes-k" => {
                i += 1;
                flags.agent.episodes_k = args.get(i).and_then(|v| v.parse().ok());
            }
            "--episodes-recent" => {
                i += 1;
                flags.agent.episodes_recent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--episodes-tokens" => {
                i += 1;
                flags.agent.episodes_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--feedback-reflection" => {
                i += 1;
                flags.agent.feedback_reflection = args.get(i).cloned();
            }
            "--feedback" => {
                i += 1;
                flags.agent.feedback = args.get(i).cloned();
            }
            "--review" => {
                i += 1;
                flags.agent.review = args.get(i).cloned();
            }
            "--review-rounds" => {
                i += 1;
                flags.agent.review_rounds = args.get(i).and_then(|v| v.parse().ok());
            }
            "--delegation-depth" => {
                i += 1;
                flags.agent.delegation_depth = args.get(i).and_then(|v| v.parse().ok());
            }
            "--config" => {
                i += 1;
                flags.common.config = args.get(i).map(PathBuf::from);
            }
            "--max-context-tokens" => {
                i += 1;
                flags.agent.max_context_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-output-tokens" => {
                i += 1;
                flags.agent.max_output_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--keep-recent" => {
                i += 1;
                flags.agent.keep_recent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--heartbeat" => {
                i += 1;
                // Legacy daemon form `--heartbeat "id|prompt|secs"`:
                // route pipe specs to `daemon_heartbeats` (strictly
                // validated by the daemon handler); numeric values
                // stay the schedule-run interval.
                if let Some(v) = args.get(i) {
                    match v.parse::<u64>() {
                        Ok(n) => flags.schedule.heartbeat = Some(n),
                        Err(_) => flags.schedule.daemon_heartbeats.push(v.clone()),
                    }
                }
            }
            "--agents" => {
                i += 1;
                flags.schedule.agents = args.get(i).and_then(|v| v.parse().ok());
            }
            "--page-budget" => {
                i += 1;
                flags.agent.page_budget = args.get(i).and_then(|v| v.parse().ok());
            }
            "--personality" => {
                i += 1;
                flags.agent.personality = args.get(i).cloned();
            }
            "--profile" => {
                i += 1;
                flags.agent.profile = args.get(i).cloned();
            }
            "--mode" => {
                i += 1;
                flags.cmd.mode = args.get(i).cloned();
            }
            "--session" => {
                i += 1;
                flags.cmd.session = args.get(i).cloned();
            }
            "--continue" => flags.cmd.continue_session = true,
            "--scope" => {
                i += 1;
                flags.cmd.scope = args.get(i).cloned();
            }
            "--latest" => flags.cmd.latest = true,
            "--prune-invalid" => flags.cmd.prune_invalid = true,
            "--candidates" => flags.cmd.candidates = true,
            "--rejected" => flags.cmd.rejected = true,
            "--release-rejected" => {
                i += 1;
                flags.cmd.release_rejected = args.get(i).cloned();
            }
            "--learning" => flags.agent.learning = true,
            "--passed" | "--failed" => {}
            "--feedback-file" => {
                i += 1;
            }
            "--needs-reflection" => {}
            "--outcome" => {
                i += 1;
            }
            "--steps" => {
                i += 1;
            }
            "--force" => flags.cmd.force = true,
            "--external" => flags.bench.external = true,
            "--live" => flags.bench.live = true,
            "--i-understand-cost" => flags.bench.i_understand_cost = true,
            "--bank" => {
                i += 1;
                flags.bench.bank = args.get(i).cloned();
            }
            "--task" => {
                i += 1;
                flags.bench.task = args.get(i).cloned();
            }
            "--seed" => {
                i += 1;
                flags.bench.seed = args.get(i).and_then(|v| v.parse().ok());
            }
            "--workspace" => {
                i += 1;
                flags.bench.workspace = args.get(i).cloned();
            }
            "--tools" => {
                i += 1;
                flags.bench.tools = args.get(i).cloned();
            }
            "--json" => flags.bench.json = true,
            "--runs" => {
                i += 1;
                flags.bench.runs = args.get(i).and_then(|v| v.parse().ok());
            }
            "--approval" => {
                i += 1;
                flags.bench.approval = args.get(i).cloned();
            }
            "--budget-usd" => {
                i += 1;
                flags.bench.budget_usd = args.get(i).and_then(|v| v.parse().ok());
            }
            "--price-input-per-1m" => {
                i += 1;
                flags.bench.price_input_per_1m = args.get(i).and_then(|v| v.parse().ok());
            }
            "--price-output-per-1m" => {
                i += 1;
                flags.bench.price_output_per_1m = args.get(i).and_then(|v| v.parse().ok());
            }
            "--spend-file" => {
                i += 1;
                flags.bench.spend_file = args.get(i).cloned();
            }
            "--probe-only" => flags.bench.probe_only = true,
            "--approve-all" => flags.agent.approve_all = true,
            "--auto-review" => flags.agent.auto_review = true,
            "--deny-gated" => flags.agent.deny_gated = true,
            "--vector" => flags.cmd.vector = true,
            "--fake" => flags.common.fake = true,
            "--online" => flags.common.online = true,
            "--save" => flags.cmd.save = true,
            "--autonomous" => flags.agent.autonomous = true,
            "--harness" => flags.schedule.harness = true,
            "--context" => flags.cmd.context = true,
            "--days" => {
                i += 1;
                flags.cmd.days = args.get(i).and_then(|v| v.parse().ok());
            }
            "--otel" => {
                i += 1;
                flags.cmd.otel = args.get(i).cloned();
            }
            "--base-url" => {
                i += 1;
                flags.cmd.base_url = args.get(i).cloned();
            }
            "--max-turns" => {
                i += 1;
                flags.agent.max_turns = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-tokens" => {
                i += 1;
                flags.agent.max_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-seconds" => {
                i += 1;
                flags.agent.max_seconds = args.get(i).and_then(|v| v.parse().ok());
            }
            "--gate-cmd" => {
                i += 1;
                flags.agent.gate_cmd = args.get(i).cloned();
            }
            "--output" => {
                i += 1;
                flags.cmd.output = args.get(i).cloned();
            }
            "--focus" => {
                i += 1;
                flags.cmd.focus = args.get(i).cloned();
            }
            "--text" => {
                i += 1;
                flags.cmd.text = args.get(i).cloned();
            }
            "--file" => {
                i += 1;
                flags.cmd.file = args.get(i).cloned();
            }
            "--daemon-heartbeat" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    flags.schedule.daemon_heartbeats.push(v.clone());
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--cwd=") {
                    flags.common.cwd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--model=") {
                    flags.common.model = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--reasoning=") {
                    flags.agent.reasoning = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--data-dir=") {
                    flags.common.data_dir = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--format=") {
                    flags.common.format = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--at=") {
                    flags.cmd.at = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--limit=") {
                    flags.cmd.limit = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--provider=") {
                    flags.common.provider = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--kind=") {
                    flags.cmd.kind = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--score=") {
                    flags.cmd.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--eval-score=") {
                    flags.cmd.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--interval=") {
                    flags.schedule.interval = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-concurrent=") {
                    flags.schedule.max_concurrent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--catch-up=") {
                    flags.schedule.catch_up = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--role=") {
                    flags.common.role = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--port=") {
                    flags.web.port = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--host=") {
                    flags.web.host = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--out=") {
                    flags.cmd.out = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--self-refine=") {
                    flags.agent.self_refine = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--review=") {
                    flags.agent.review = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--episodes=") {
                    flags.agent.episodes = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--episodes-k=") {
                    flags.agent.episodes_k = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--episodes-recent=") {
                    flags.agent.episodes_recent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--episodes-tokens=") {
                    flags.agent.episodes_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--feedback-reflection=") {
                    flags.agent.feedback_reflection = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--feedback=") {
                    flags.agent.feedback = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--review-rounds=") {
                    flags.agent.review_rounds = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--delegation-depth=") {
                    flags.agent.delegation_depth = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--config=") {
                    flags.common.config = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--max-context-tokens=") {
                    flags.agent.max_context_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-output-tokens=") {
                    flags.agent.max_output_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--keep-recent=") {
                    flags.agent.keep_recent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-turns=") {
                    flags.agent.max_turns = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-tokens=") {
                    flags.agent.max_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-seconds=") {
                    flags.agent.max_seconds = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--gate-cmd=") {
                    flags.agent.gate_cmd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--output=") {
                    flags.cmd.output = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--focus=") {
                    flags.cmd.focus = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--text=") {
                    flags.cmd.text = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--file=") {
                    flags.cmd.file = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--daemon-heartbeat=") {
                    flags.schedule.daemon_heartbeats.push(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--bank=") {
                    flags.bench.bank = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--task=") {
                    flags.bench.task = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--seed=") {
                    flags.bench.seed = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--workspace=") {
                    flags.bench.workspace = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--tools=") {
                    flags.bench.tools = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--runs=") {
                    flags.bench.runs = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--approval=") {
                    flags.bench.approval = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--budget-usd=") {
                    flags.bench.budget_usd = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--price-input-per-1m=") {
                    flags.bench.price_input_per_1m = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--price-output-per-1m=") {
                    flags.bench.price_output_per_1m = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--spend-file=") {
                    flags.bench.spend_file = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--heartbeat=") {
                    match v.parse::<u64>() {
                        Ok(n) => flags.schedule.heartbeat = Some(n),
                        Err(_) => flags.schedule.daemon_heartbeats.push(v.to_owned()),
                    }
                } else if let Some(v) = other.strip_prefix("--agents=") {
                    flags.schedule.agents = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--page-budget=") {
                    flags.agent.page_budget = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--personality=") {
                    flags.agent.personality = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--days=") {
                    flags.cmd.days = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--otel=") {
                    flags.cmd.otel = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--profile=") {
                    flags.agent.profile = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--mode=") {
                    flags.cmd.mode = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--session=") {
                    flags.cmd.session = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--scope=") {
                    flags.cmd.scope = Some(v.to_owned());
                } else if other == "--" {
                    // everything after is positional
                    flags.common.positional.extend_from_slice(&args[i + 1..]);
                    break;
                } else if other.starts_with("--") {
                    anyhow::bail!("unknown flag: {other}");
                } else {
                    flags.common.positional.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    if flags.agent.approve_all && flags.agent.deny_gated {
        anyhow::bail!("--approve-all and --deny-gated are mutually exclusive");
    }
    if let Some(role) = &flags.common.role
        && ModelRole::parse(role).is_none()
    {
        anyhow::bail!(
            "unknown --role {role:?} (expected planner|worker|reviewer|compactor|embedder)"
        );
    }
    Ok(flags)
}

/// Remove handler-local flags (and their values) from `args`, for
/// handing the remainder to [`parse_flags`]. Subcommands that parse
/// their own extra flags by scanning the raw args (the `sessions`
/// `--max-depth` precedent) use this so the strict shared parser
/// never sees flags it does not own — including the `--name=value`
/// forms. The caller keeps scanning the original slice.
pub(crate) fn peel_local_flags(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bare = arg.strip_prefix("--").unwrap_or(arg.as_str());
        if bool_flags.contains(&bare) {
            i += 1;
            continue;
        }
        if value_flags.contains(&bare) {
            i += 2;
            continue;
        }
        if let Some(name) = arg
            .strip_prefix("--")
            .and_then(|rest| rest.split_once('=').map(|(name, _)| name))
            && (value_flags.contains(&name) || bool_flags.contains(&name))
        {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

/// Resolved routing role for this invocation (`--role`, else
/// `$PRIMECORTEX_ROLE`, else Worker).
pub(crate) fn flags_role(flags: &Flags) -> ModelRole {
    flags
        .common
        .role
        .as_deref()
        .and_then(ModelRole::parse)
        .or_else(|| {
            env_nonempty("PRIMECORTEX_ROLE")
                .as_deref()
                .and_then(ModelRole::parse)
        })
        .unwrap_or(ModelRole::Worker)
}

pub(crate) fn data_dir(flags: &Flags) -> PathBuf {
    resolve_data_dir(
        flags.common.data_dir.as_deref(),
        data_dir_from_env().as_deref(),
    )
}

pub(crate) fn cwd(flags: &Flags) -> String {
    flags.common.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map_or_else(|_| ".".to_owned(), |p| p.to_string_lossy().into_owned())
    })
}

/// Autonomous budget from flags (`--max-turns`/`--max-tokens`/
/// `--max-seconds`); unset dimensions stay unbounded. Defaults when
/// `--autonomous` is set without explicit caps: turns unbounded,
/// tokens unbounded, time unbounded — the gate still decides success
/// honestly (a budget is a LIMIT, never a success claim).
pub(crate) fn flags_autonomous_budget(flags: &Flags) -> primecortex_orchestrate::AutonomousBudget {
    primecortex_orchestrate::AutonomousBudget {
        max_turns: flags.agent.max_turns,
        max_tokens: flags.agent.max_tokens,
        max_duration: flags.agent.max_seconds.map(std::time::Duration::from_secs),
    }
}

/// Print one autonomous outcome (stop kind + budget accounting + gate
/// verdict). The gate line is the only success evidence; the budget
/// lines are limits.
pub(crate) fn print_autonomous(out: &primecortex_orchestrate::AutonomousOutcome) {
    println!(
        "[autonomous: stop={} turns={} tokens={} elapsed={}s]",
        out.stop.kind(),
        out.turns_run,
        out.total_tokens,
        out.elapsed.as_secs()
    );
    match &out.stop {
        primecortex_orchestrate::AutonomousStop::BudgetExhausted { dimension, detail } => {
            println!(
                "[autonomous: budget exhausted ({dimension}): {detail} — a limit, not a result]"
            );
        }
        primecortex_orchestrate::AutonomousStop::IncompleteTurn { turn } => {
            println!("[autonomous: turn {turn} ended without a clean stop]");
        }
        primecortex_orchestrate::AutonomousStop::FailedTurn { turn, error } => {
            println!("[autonomous: turn {turn} failed: {error}]");
        }
        primecortex_orchestrate::AutonomousStop::Completed => {}
    }
    match &out.gate {
        primecortex_orchestrate::GateOutcome::NotConfigured => {
            println!("[gate: not configured — no success evidence beyond a clean finish]");
        }
        primecortex_orchestrate::GateOutcome::Passed {
            command,
            output_tail,
        } => {
            println!("[gate: PASSED ({command})]");
            if !output_tail.trim().is_empty() {
                println!("{}", output_tail.trim_end());
            }
        }
        primecortex_orchestrate::GateOutcome::Failed {
            command,
            exit_code,
            output_tail,
        } => {
            println!(
                "[gate: FAILED ({command}, exit {})]",
                exit_code.map_or_else(|| "signal/spawn".to_owned(), |c| c.to_string())
            );
            if !output_tail.trim().is_empty() {
                println!("{}", output_tail.trim_end());
            }
        }
    }
}
