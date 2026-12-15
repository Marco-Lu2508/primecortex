//! PrimeCortex library runner for the neutral bank (T18 item 3).
//!
//! Per task (× `runs`): fresh temp workspace seeded from `seed/`,
//! one agent turn under the rich profile with the caller's guardrail
//! budgets (no retries anywhere — the rig-v2 rule), then rig-v2
//! artifact checks scored from the post-run workspace. Browser
//! tasks serve their seed HTML from a `127.0.0.1` fixture server
//! ([`super::server`]) and substitute `__BENCH_URL__` in the prompt;
//! without `PRIMECORTEX_CHROMIUM` pointing at an existing binary
//! they honestly produce `passed = false` with an Unsupported note
//! and no fabricated turn. Steps/tokens come from the turn outcome
//! plus the trace recorder — `None` when the provider reported
//! none, never estimated.

use super::bank::{HarnessBank, HarnessTask, TaskKind};
use super::schema::{BenchRow, SCHEMA_VERSION, current_git_sha, host_cpu_label, now_unix};
use super::server::FixtureServer;
use crate::scenario::{ArtifactCheck, CheckResult, TraceInfo, evaluate_check, safe_join};
use crate::trace::TraceRecorder;
use primecortex_core::Agent;
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::{HarnessProfile as ToolsProfile, ToolContext, profiled_registry};
use primecortex_types::{ContentPart, Message};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Per-command cap for `command_exit0` checks (bank spec).
pub const COMMAND_CHECK_TIMEOUT_SECS: u64 = 60;

/// Runner options shared by every task in a bank run.
#[derive(Debug, Clone)]
pub struct RunBankOpts {
    /// Harness label stamped on rows (default `primecortex`).
    pub harness: String,
    /// Arm label stamped on rows (`fake` default; CLI live uses
    /// `live`). Fake rows must never claim `live`.
    pub arm: String,
    /// Base seed; repetition `i` of a task runs with `seed_base + i`.
    pub seed_base: u64,
    /// Repetitions per task (≥1; 0 treated as 1).
    pub runs: usize,
    /// `(input, output)` USD per 1M tokens for live cost pricing;
    /// `None` = rows carry `cost_usd = None`.
    pub prices: Option<(f64, f64)>,
    /// Model label override; default is the provider's own.
    pub model: Option<String>,
}

impl Default for RunBankOpts {
    fn default() -> Self {
        Self {
            harness: "primecortex".to_owned(),
            arm: "fake".to_owned(),
            seed_base: 0,
            runs: 1,
            prices: None,
            model: None,
        }
    }
}

static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

/// True when `PRIMECORTEX_CHROMIUM` names an existing file. The
/// interactive browser tools may auto-detect a binary, but the bench
/// runner gate is deliberately stricter (explicit config only) so a
/// browser row never silently depends on host PATH luck.
#[must_use]
pub fn chromium_configured() -> bool {
    std::env::var("PRIMECORTEX_CHROMIUM").is_ok_and(|v| {
        let v = v.trim();
        !v.is_empty() && Path::new(v).is_file()
    })
}

/// Run every bank task `opts.runs` times against `provider`.
pub async fn run_bank(
    bank: &HarnessBank,
    provider: Arc<dyn Provider>,
    opts: &RunBankOpts,
) -> Vec<BenchRow> {
    let git_sha = current_git_sha();
    let tools = Arc::new(profiled_registry(
        &primecortex_tools::builtin_registry(),
        ToolsProfile::Rich,
    ));
    let runs = opts.runs.max(1);
    let mut rows = Vec::new();
    for task in &bank.tasks {
        for rep in 0..runs {
            rows.push(run_one(bank, task, &provider, &tools, opts, rep, &git_sha).await);
        }
    }
    rows
}

#[allow(clippy::too_many_arguments)]
async fn run_one(
    bank: &HarnessBank,
    task: &HarnessTask,
    provider: &Arc<dyn Provider>,
    tools: &Arc<primecortex_tools::ToolRegistry>,
    opts: &RunBankOpts,
    rep: usize,
    git_sha: &str,
) -> BenchRow {
    let started = now_unix();
    let wall = Instant::now();
    let seed = opts.seed_base + rep as u64;
    let model = opts
        .model
        .clone()
        .unwrap_or_else(|| provider.default_model().to_owned());
    let mut row = BenchRow {
        schema_version: SCHEMA_VERSION,
        run_id: format!("{}-{}-{}-{rep}", bank.name, task.id, seed),
        bank_name: bank.name.clone(),
        bank_version: bank.version,
        task_id: task.id.clone(),
        kind: task.kind.as_str().to_owned(),
        harness: opts.harness.clone(),
        arm: opts.arm.clone(),
        model,
        provider_slug: provider.slug().to_owned(),
        seed,
        passed: false,
        score: 0.0,
        steps: None,
        input_tokens: None,
        output_tokens: None,
        wall_ms: 0,
        cost_usd: None,
        started_at_unix: started,
        git_sha: git_sha.to_owned(),
        host_cpu: host_cpu_label(),
        note: None,
    };
    if task.kind == TaskKind::Browser && !chromium_configured() {
        row.note = Some(
            "unsupported: PRIMECORTEX_CHROMIUM is not set to an existing Chromium \
             binary; browser task not run (no fabricated pass)"
                .to_owned(),
        );
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    }
    let Some(root) = make_workspace(task) else {
        row.note = Some("infra: could not seed temp workspace".to_owned());
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    };
    let server = if task.kind == TaskKind::Browser {
        FixtureServer::start(root.clone()).ok()
    } else {
        None
    };
    let mut prompt = task.prompt_text.clone();
    if let Some(srv) = &server {
        let page = first_html_rel(&task.seed_path).unwrap_or_else(|| "index.html".to_owned());
        prompt = prompt.replace("__BENCH_URL__", &srv.url_for(&page));
    }
    let mut cfg = AgentConfig::default();
    cfg.checkpoints = false;
    cfg.profile = ToolsProfile::Rich;
    let recorder = Arc::new(TraceRecorder::new(
        format!("harness-bench-{}", task.id),
        0,
        row.model.clone(),
    ));
    let agent =
        Agent::new(Arc::clone(provider), Arc::clone(tools), cfg).with_observer(recorder.clone());
    let ctx = ToolContext {
        cwd: root.to_string_lossy().into_owned(),
        session_id: format!("harness-bench-{}", task.id),
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(task.timeout_secs.max(1)),
        agent.run_turn(&mut history, prompt, &ctx),
    )
    .await;
    let records = recorder.finish();
    row.input_tokens = sum_tokens(records.iter().map(|r| r.input_tokens), true);
    row.output_tokens = sum_tokens(records.iter().map(|r| r.output_tokens), false);
    let mut note_parts: Vec<String> = Vec::new();
    let (tools_run, loop_guard_stopped, turn_ok) = match &outcome {
        Ok(Ok(out)) => {
            row.steps = Some(u64::try_from(out.steps).unwrap_or(u64::MAX));
            (out.tools_run.clone(), out.loop_guard_stopped, true)
        }
        Ok(Err(e)) => {
            note_parts.push(format!("turn error: {e}"));
            (Vec::new(), false, false)
        }
        Err(_) => {
            note_parts.push(format!("turn timeout after {}s", task.timeout_secs));
            (Vec::new(), false, false)
        }
    };
    let trace = TraceInfo {
        tools_run,
        tool_error_seen: history.iter().any(|m| {
            m.content
                .iter()
                .any(|p| matches!(p, ContentPart::ToolResult { is_error: true, .. }))
        }) || records.iter().any(|r| r.tools.iter().any(|t| t.is_error)),
        loop_threshold: AgentConfig::default().guardrails.max_repeats,
        loop_guard_stopped,
    };
    let results = evaluate_checks(&task.checks, &root, &trace);
    let passed_checks = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    row.score = if total == 0 {
        0.0
    } else {
        passed_checks as f64 / total as f64
    };
    row.passed = total > 0 && passed_checks == total && turn_ok;
    if opts.arm == "live" && (row.input_tokens.is_some() || row.output_tokens.is_some()) {
        // Caller prices win; otherwise the per-model price table
        // (the free live benchmark model prices at 0, so its rows
        // record an explicit 0.0 rather than unknown cost).
        let prices = opts
            .prices
            .or_else(|| super::guard::model_price_per_1m(&row.model));
        if let Some((pi, po)) = prices {
            row.cost_usd = Some(
                row.input_tokens.unwrap_or(0) as f64 * pi / 1_000_000.0
                    + row.output_tokens.unwrap_or(0) as f64 * po / 1_000_000.0,
            );
        }
    }
    if !note_parts.is_empty() {
        row.note = Some(note_parts.join("; "));
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
    row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
    row
}

fn sum_tokens(it: impl Iterator<Item = Option<u64>>, _input: bool) -> Option<u64> {
    let mut any = false;
    let mut sum: u64 = 0;
    for v in it {
        if let Some(n) = v {
            any = true;
            sum += n;
        }
    }
    any.then_some(sum)
}

pub(crate) fn evaluate_checks(
    checks: &[ArtifactCheck],
    root: &Path,
    trace: &TraceInfo,
) -> Vec<CheckResult> {
    checks
        .iter()
        .map(|c| match c {
            ArtifactCheck::CommandExit0 { command, args } => {
                evaluate_command_capped(command, args, root)
            }
            other => evaluate_check(other, root, trace),
        })
        .collect()
}

/// `command_exit0` with the bank's 60s cap (the shared rig evaluator
/// applies no timeout; bench tasks must not hang a run forever).
fn evaluate_command_capped(command: &str, args: &[String], root: &Path) -> CheckResult {
    let label = ArtifactCheck::CommandExit0 {
        command: command.to_owned(),
        args: args.to_vec(),
    }
    .label();
    let mut child = match std::process::Command::new(command)
        .args(args)
        .current_dir(root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                label,
                passed: false,
                detail: format!("{command} spawn failed: {e}"),
            };
        }
    };
    let deadline = Instant::now() + Duration::from_secs(COMMAND_CHECK_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return CheckResult {
                    label,
                    passed: status.success(),
                    detail: format!("{command} exited {:?}", status.code()),
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CheckResult {
                        label,
                        passed: false,
                        detail: format!("{command} exceeded {}s cap", COMMAND_CHECK_TIMEOUT_SECS),
                    };
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return CheckResult {
                    label,
                    passed: false,
                    detail: format!("{command} wait failed: {e}"),
                };
            }
        }
    }
}

fn first_html_rel(seed: &Path) -> Option<String> {
    fn walk(dir: &Path, base: &Path) -> Option<String> {
        let mut names: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir).ok()? {
            let Ok(entry) = entry else { continue };
            names.push(entry.path());
        }
        names.sort();
        // Files first at this level, then subdirs (breadth-ish):
        // fixtures are flat in v1, so this is just determinism.
        for p in &names {
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == "html" || e == "htm")
            {
                return p
                    .strip_prefix(base)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"));
            }
        }
        for p in &names {
            if p.is_dir()
                && let Some(found) = walk(p, base)
            {
                return Some(found);
            }
        }
        None
    }
    if seed.is_file() {
        return Some(
            seed.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "index.html".to_owned()),
        );
    }
    walk(seed, seed)
}

fn make_workspace(task: &HarnessTask) -> Option<PathBuf> {
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "pc-harness-bench-{}-{seq}-{}",
        std::process::id(),
        task.id
    ));
    std::fs::create_dir_all(&root).ok()?;
    copy_seed(&task.seed_path, &root)?;
    root.canonicalize().ok().or(Some(root))
}

fn copy_seed(seed: &Path, root: &Path) -> Option<()> {
    if seed.is_file() {
        let name = seed.file_name()?;
        std::fs::copy(seed, root.join(name)).ok()?;
        return Some(());
    }
    fn walk(src_dir: &Path, base: &Path, root: &Path) -> Option<()> {
        for entry in std::fs::read_dir(src_dir).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            let rel = path.strip_prefix(base).ok()?;
            // Reuse the rig-v2 escape rule for every copied name.
            let dest = safe_join(root, &rel.to_string_lossy())?;
            if path.is_dir() {
                std::fs::create_dir_all(&dest).ok()?;
                walk(&path, base, root)?;
            } else {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).ok()?;
                }
                std::fs::copy(&path, &dest).ok()?;
            }
        }
        Some(())
    }
    walk(seed, seed, root)
}
