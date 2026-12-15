//! PrimeCortex library runner for the neutral bank (T18 item 3).
//!
//! Per task (× `runs`): fresh temp workspace seeded from `seed/`,
//! one agent turn under the rich profile with the caller's guardrail
//! budgets (no retries anywhere — the rig-v2 rule), then rig-v2
//! artifact checks scored from the post-run workspace. Browser
//! tasks serve their `site/` page (never copied into the
//! workspace) from a `127.0.0.1` fixture server
//! ([`super::server`]) and substitute `__BENCH_URL__` in the prompt;
//! without `PRIMECORTEX_CHROMIUM` pointing at an existing binary
//! they honestly produce `passed = false` with an Unsupported note
//! and no fabricated turn. Steps/tokens come from the turn outcome
//! plus the trace recorder — `None` when the provider reported
//! none, never estimated.

use super::bank::{HarnessBank, HarnessTask, TaskKind};
use super::schema::{BenchRow, SCHEMA_VERSION, current_git_sha, host_cpu_label, now_unix};
use super::server::FixtureServer;
use super::support::{evaluate_checks, first_html_rel, make_workspace};
use crate::scenario::TraceInfo;
use crate::trace::TraceRecorder;
use primecortex_core::Agent;
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::{
    HarnessProfile as ToolsProfile, PrivateOriginAllowlist, ToolContext,
    clear_browser_private_allowlist, profiled_registry, set_browser_private_allowlist,
};
use primecortex_types::{ContentPart, Message};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-command cap for `command_exit0` checks (bank spec).
pub const COMMAND_CHECK_TIMEOUT_SECS: u64 = 60;

/// Approval policy for bench runs (T25 item 3): the workspace is a
/// throwaway temp dir, so unattended approval matches how the
/// foreign-harness arm runs. The policy is stamped into every
/// row's `note` as `approval=auto|deny`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalPolicy {
    /// Approve every gated tool call (default).
    #[default]
    Auto,
    /// Deny every gated tool call (no approver wired; headless
    /// denial text, recorded in the row note).
    Deny,
}

impl ApprovalPolicy {
    /// Stable label (`auto` | `deny`) for row notes and `--approval`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Deny => "deny",
        }
    }

    /// Parse a `--approval` value (`auto` | `deny`, case-insensitive).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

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
    /// Approval policy stamped on every row (`approval=auto|deny`).
    pub approval: ApprovalPolicy,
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
            approval: ApprovalPolicy::Auto,
        }
    }
}

/// Row-note fragment for the approval policy (`approval=auto|deny`),
/// present on every row this runner emits.
fn approval_note(opts: &RunBankOpts) -> String {
    format!("approval={}", opts.approval.as_str())
}

/// True when the turn history holds a headless approval denial
/// (the core loop's denial text in a tool result).
fn history_has_headless_denial(history: &[Message]) -> bool {
    history.iter().any(|m| {
        m.content.iter().any(|p| {
            matches!(p, ContentPart::ToolResult { content, .. }
                if content.to_string().contains("no interactive approver in this run (headless)"))
        })
    })
}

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
        row.note = Some(format!(
            "unsupported: PRIMECORTEX_CHROMIUM is not set to an existing Chromium \
             binary; browser task not run (no fabricated pass); {}",
            approval_note(opts)
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    }
    if task.kind == TaskKind::Browser && !task.site_path.is_dir() {
        // Loader validation normally catches this; fail honestly
        // instead of serving the workspace (which must not hold
        // the page) if a task was built by hand.
        row.note = Some(format!(
            "infra: browser task site dir missing (site/ is served, never seeded); {}",
            approval_note(opts)
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    }
    let Some(root) = make_workspace(task) else {
        row.note = Some(format!(
            "infra: could not seed temp workspace; {}",
            approval_note(opts)
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    };
    // Browser pages are served from the task's site/ dir, which is
    // never copied into the workspace (T25 add-on): the agent can
    // only reach the page through the fixture-server URL.
    let server = if task.kind == TaskKind::Browser {
        FixtureServer::start(task.site_path.clone()).ok()
    } else {
        None
    };
    let mut prompt = task.prompt_text.clone();
    if let Some(srv) = &server {
        let page = first_html_rel(&task.site_path).unwrap_or_else(|| "index.html".to_owned());
        prompt = prompt.replace("__BENCH_URL__", &srv.url_for(&page));
    }
    // Browser tasks: allowlist exactly this fixture server's
    // origin for this run's tool session (in-process API keyed by
    // session id — never process-global env, so parallel runs
    // cannot leak origins into each other). The origin is stamped
    // into the row note as `browser_allow=<origin>`.
    let session_id = format!("harness-bench-{}", task.id);
    let mut browser_allow_note: Option<String> = None;
    let mut browser_allow_error: Option<String> = None;
    if let Some(srv) = &server {
        let origin = srv.origin();
        match PrivateOriginAllowlist::from_origin(&origin) {
            Ok(list) => {
                set_browser_private_allowlist(&session_id, Arc::new(list));
                browser_allow_note = Some(format!("browser_allow={origin}"));
            }
            Err(e) => browser_allow_error = Some(format!("browser allowlist unavailable: {e}")),
        }
    }
    let cfg = AgentConfig {
        checkpoints: false,
        profile: ToolsProfile::Rich,
        ..Default::default()
    };
    let recorder = Arc::new(TraceRecorder::new(
        format!("harness-bench-{}", task.id),
        0,
        row.model.clone(),
    ));
    let agent =
        Agent::new(Arc::clone(provider), Arc::clone(tools), cfg).with_observer(recorder.clone());
    // bench --approval: `auto` approves every gated call in the
    // throwaway temp workspace; `deny` wires no approver, so gated
    // calls get the headless denial text (recorded in the row note).
    let agent = match opts.approval {
        ApprovalPolicy::Auto => {
            let approver: primecortex_core::agent::Approver =
                Arc::new(|_tool: &str, _args: &serde_json::Value| true);
            agent.with_approver(approver)
        }
        ApprovalPolicy::Deny => agent,
    };
    let ctx = ToolContext {
        cwd: root.to_string_lossy().into_owned(),
        session_id: session_id.clone(),
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(task.timeout_secs.max(1)),
        agent.run_turn(&mut history, prompt, &ctx),
    )
    .await;
    let records = recorder.finish();
    clear_browser_private_allowlist(&session_id);
    row.input_tokens = sum_tokens(records.iter().map(|r| r.input_tokens));
    row.output_tokens = sum_tokens(records.iter().map(|r| r.output_tokens));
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
    if history_has_headless_denial(&history) {
        note_parts
            .push("approval denied: no interactive approver in this run (headless)".to_owned());
    }
    if let Some(note) = browser_allow_note {
        note_parts.push(note);
    }
    if let Some(err) = browser_allow_error {
        note_parts.push(err);
    }
    note_parts.push(approval_note(opts));
    if !note_parts.is_empty() {
        row.note = Some(note_parts.join("; "));
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
    row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
    row
}

fn sum_tokens(it: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut any = false;
    let mut sum: u64 = 0;
    for n in it.flatten() {
        any = true;
        sum += n;
    }
    any.then_some(sum)
}
