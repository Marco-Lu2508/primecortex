//! PrimeCortex library runner for the neutral bank (T18 item 3).
//!
//! Per task (× `runs`): fresh temp workspace seeded from `seed/`,
//! one agent turn under `opts.profile` (default Smart, the CLI
//! default — T28 bench honesty: the bench now measures what
//! users get) with the caller's guardrail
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
use super::runaway_note::{runaway_note, runaway_note_from_records};
use super::schema::{
    BenchRow, SCHEMA_VERSION, format_tools_note, git_sha_and_source, host_cpu_label, now_unix,
};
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
    /// Harness profile the agent turns run under, stamped on every
    /// row as `profile=<name>`. Default [`ToolsProfile::Smart`] —
    /// the CLI default (`primecortex run` with no `--profile`) —
    /// so a default bench measures what users get;
    /// `--profile rich` on `bench harness` reproduces the old
    /// all-schemas-upfront numbers.
    pub profile: ToolsProfile,
    /// Learning-store data dir (T30 learning track): when `Some`,
    /// every turn opens `<dir>/memory.db` + `<dir>/sessions.db` and
    /// attaches them as the profile/lesson store and reflection
    /// buffer (plus the run provider as reflector on live arms),
    /// so lessons written by one instance are visible to the next
    /// instance sharing the dir. `None` (default) = no learning
    /// stores, behaviour unchanged.
    pub data_dir: Option<std::path::PathBuf>,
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
            profile: ToolsProfile::Smart,
            data_dir: None,
        }
    }
}

/// Row-note fragments present on every row this runner emits:
/// `profile=<name>` (the profile the turn actually ran under).
fn profile_note(opts: &RunBankOpts) -> String {
    format!("profile={}", opts.profile.as_str())
}

/// Row-note fragment for the approval policy (`approval=auto|deny`),
/// present on every row this runner emits.
fn approval_note(opts: &RunBankOpts) -> String {
    format!("approval={}", opts.approval.as_str())
}

/// `git_src=build|cwd-head|unknown` fragment for row notes: which
/// source produced the row's `git_sha` (build-time stamp unless
/// the build had no git — see `schema::git_sha_and_source`).
fn git_src_note(git_src: &str) -> String {
    format!("git_src={git_src}")
}

/// The `profile=…; tools=…; git_src=…` fragment block present on
/// every row note this runner emits (T28 bench honesty).
fn row_fragments(opts: &RunBankOpts, git_src: &str, tools_run: &[String]) -> String {
    format!(
        "{}; {}; {}",
        profile_note(opts),
        format_tools_note(tools_run),
        git_src_note(git_src)
    )
}

/// Executed-tool names from a partial (error/timeout) history:
/// assistant tool calls that received a result, in call order.
/// Used only when no `TurnOutcome` exists; the outcome's
/// `tools_run` stays authoritative for finished turns.
fn executed_tools_from_history(history: &[Message]) -> Vec<String> {
    use std::collections::HashSet;
    let mut resulted: HashSet<&str> = HashSet::new();
    for msg in history {
        if msg.role != primecortex_types::Role::Tool {
            continue;
        }
        for part in &msg.content {
            if let ContentPart::ToolResult { tool_call_id, .. } = part {
                resulted.insert(tool_call_id.as_str());
            }
        }
    }
    let mut out = Vec::new();
    for msg in history {
        if msg.role != primecortex_types::Role::Assistant {
            continue;
        }
        for part in &msg.content {
            if let ContentPart::ToolCall { id, name, .. } = part
                && resulted.contains(id.as_str())
            {
                out.push(name.clone());
            }
        }
    }
    out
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
    let (git_sha, git_src) = git_sha_and_source();
    let mut base_registry = primecortex_tools::builtin_registry();
    // T32 agentic path: with a learning data dir the core memory
    // tools join the offered toolset bound to the SAME store file
    // the turn attaches as `profile_store`/`cfg` learning store —
    // `memory.add` (kind=lesson) then lands in the attached
    // learning store. Under Smart it is eager (see
    // `SMART_EAGER_TOOLS`); under Rich it is upfront as before.
    if let Some(data_dir) = &opts.data_dir {
        let _ = std::fs::create_dir_all(data_dir);
        if let Ok(memory) = primecortex_memory::MemoryStore::open(data_dir.join("memory.db")) {
            primecortex_core::register_core_agent_tools(
                &mut base_registry,
                &primecortex_core::CoreToolDeps {
                    memory_store: Some(Arc::new(std::sync::Mutex::new(memory))),
                    ..Default::default()
                },
            );
        }
    }
    let tools = Arc::new(profiled_registry(&base_registry, opts.profile));
    let runs = opts.runs.max(1);
    let mut rows = Vec::new();
    for task in &bank.tasks {
        for rep in 0..runs {
            rows.push(run_one(bank, task, &provider, &tools, opts, rep, &git_sha, git_src).await);
        }
    }
    // Bench-run end (T28 F3): close every browser session the
    // bank opened — per-task closes in `run_one` handle the
    // normal path; this backstop covers any other registry key.
    primecortex_tools::close_all_browser_sessions().await;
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
    git_src: &str,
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
             binary; browser task not run (no fabricated pass); {}; {}",
            approval_note(opts),
            row_fragments(opts, git_src, &[])
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    }
    if task.kind == TaskKind::Browser && !task.site_path.is_dir() {
        // Loader validation normally catches this; fail honestly
        // instead of serving the workspace (which must not hold
        // the page) if a task was built by hand.
        row.note = Some(format!(
            "infra: browser task site dir missing (site/ is served, never seeded); {}; {}",
            approval_note(opts),
            row_fragments(opts, git_src, &[])
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    }
    let Some(root) = make_workspace(task) else {
        row.note = Some(format!(
            "infra: could not seed temp workspace; {}; {}",
            approval_note(opts),
            row_fragments(opts, git_src, &[])
        ));
        row.wall_ms = u64::try_from(wall.elapsed().as_millis()).unwrap_or(u64::MAX);
        return row;
    };
    // Browser pages are served from the task's site/ dir, which is
    // never copied into the workspace (T25 add-on): the agent can
    // only reach the page through the fixture-server URL.
    let server = if task.kind == TaskKind::Browser {
        // PROV-23: per-run RANDOM confirmation code issued by the
        // server (unknowable without the POST round-trip); the
        // runner records it below for the scorer. The deterministic
        // per-seed derivation remains only on the manual parity path.
        FixtureServer::start_with_random_code(task.site_path.clone(), 0).ok()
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
    let mut cfg = AgentConfig {
        checkpoints: false,
        profile: opts.profile,
        ..Default::default()
    };
    // Learning track (T30): attach the data dir's memory/session
    // stores so lessons/reflections carry across instances that
    // share the dir. Open failure leaves the stores detached (the
    // turn still runs; the note records nothing — matches the CLI
    // attach path's best-effort posture).
    if let Some(data_dir) = &opts.data_dir {
        let _ = std::fs::create_dir_all(data_dir);
        if let Ok(memory) = primecortex_memory::MemoryStore::open(data_dir.join("memory.db")) {
            cfg.profile_store = Some(Arc::new(std::sync::Mutex::new(memory)));
        }
        if let Ok(sessions) = primecortex_core::SessionStore::open(data_dir.join("sessions.db")) {
            cfg.reflections = Some(Arc::new(sessions));
        }
        if opts.arm == "live" {
            // The real post-turn learning pass (reflection +
            // distilled lessons) runs only against a real
            // provider; fake arms attach the stores read-side so
            // the plumbing (shared dir → injected lessons) is
            // what the offline track measures.
            cfg.reflector_provider = Some(Arc::clone(provider));
        }
    }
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
    // Task end (T28 F3): close this task's browser sessions —
    // the shared session `browser.open` defaults to, and the
    // per-session key — so no Chromium tree or ephemeral profile
    // dir outlives the task (or leaks into the next task's run).
    if task.kind == TaskKind::Browser {
        primecortex_tools::close_browser_session("shared").await;
        primecortex_tools::close_browser_session(&session_id).await;
    }
    row.input_tokens = sum_tokens(records.iter().map(|r| r.input_tokens));
    row.output_tokens = sum_tokens(records.iter().map(|r| r.output_tokens));
    // W6 T45: critic spend is not a main-loop step, so fold the
    // review facts' prompt/completion split into the row totals
    // (bench token totals include the critic, like session usage).
    let review_prompt: u64 = records
        .iter()
        .flat_map(|r| &r.reviews)
        .map(|rev| rev.prompt_tokens)
        .sum();
    let review_completion: u64 = records
        .iter()
        .flat_map(|r| &r.reviews)
        .map(|rev| rev.completion_tokens)
        .sum();
    row.input_tokens = row.input_tokens.map(|b| b.saturating_add(review_prompt));
    row.output_tokens = row
        .output_tokens
        .map(|b| b.saturating_add(review_completion));
    let mut note_parts: Vec<String> = Vec::new();
    let runaway_text = match &outcome {
        Ok(Ok(out)) => runaway_note(&out.runaway),
        _ => runaway_note_from_records(&records),
    };
    let (tools_run, loop_guard_stopped, turn_ok) = match &outcome {
        Ok(Ok(out)) => {
            row.steps = Some(u64::try_from(out.steps).unwrap_or(u64::MAX));
            (out.tools_run.clone(), out.loop_guard_stopped, true)
        }
        Ok(Err(e)) => {
            note_parts.push(format!("turn error: {e}"));
            (executed_tools_from_history(&history), false, false)
        }
        Err(_) => {
            note_parts.push(format!("turn timeout after {}s", task.timeout_secs));
            (executed_tools_from_history(&history), false, false)
        }
    };
    // Formatted before `tools_run` moves into the trace info below.
    let row_fragments_text = row_fragments(opts, git_src, &tools_run);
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
    // Code tasks (T30): pristine tests/harness scripts overwrite
    // whatever the agent left there BEFORE checks run, and the
    // per-seed confirmation-code placeholder in check needles
    // becomes the exact code this run's fixture server issued.
    super::support::restore_pristine(task, &root);
    // PROV-23: substitute the code THIS server issued (random per
    // run); without a server (non-browser task) falls back to the
    // deterministic per-seed derivation, which no browser proof
    // depends on in that case.
    let effective_checks = match &server {
        Some(srv) => super::support::substitute_code(&task.checks, srv.confirmation_code()),
        None => super::support::substitute_seed_code(&task.checks, seed),
    };
    let results = evaluate_checks(&effective_checks, &root, &trace);
    let passed_checks = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    row.score = if total == 0 {
        0.0
    } else {
        passed_checks as f64 / total as f64
    };
    row.passed = total > 0 && passed_checks == total && turn_ok;
    // PROV-2: live cost prices EVERY reported side, cache tokens
    // at the higher rate; any record missing a side (or invalid
    // prices) leaves cost unknown (None) instead of silently
    // pricing the missing side at 0 (conservative billing rule).
    if opts.arm == "live" {
        // D7: price the model that SERVED the steps, not the
        // requested label. One distinct served model → its table
        // price (else caller prices); several distinct served
        // models across steps → no single price pair can price
        // the aggregate honestly, so cost stays unknown.
        // No served tags (pre-D7 records) → previous behaviour.
        let mut served: Vec<&str> = Vec::new();
        for r in &records {
            let m = r.served_model.trim();
            if !m.is_empty() && !served.contains(&m) {
                served.push(m);
            }
        }
        let prices = match served.as_slice() {
            [] => opts
                .prices
                .or_else(|| super::guard::model_price_per_1m(&row.model)),
            [one] => super::guard::model_price_per_1m(one).or(opts.prices),
            _ => None,
        };
        if let Some((pi, po)) = prices {
            row.cost_usd = live_cost_usd(&records, pi, po);
        }
    }
    if history_has_headless_denial(&history) {
        note_parts
            .push("approval denied: no interactive approver in this run (headless)".to_owned());
    }
    // T46: feed the bench grade back as an external session verdict.
    if let Some(data_dir) = &opts.data_dir {
        let calls: Vec<String> = history
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|part| match part {
                ContentPart::ToolCall {
                    name, arguments, ..
                } => Some(format!("{name} {arguments}")),
                _ => None,
            })
            .collect();
        super::learning_count::feed_session_verdict(
            data_dir,
            &session_id,
            row.passed,
            row.steps,
            &calls,
        );
    }
    if let Some(note) = browser_allow_note {
        note_parts.push(note);
    }
    if let Some(err) = browser_allow_error {
        note_parts.push(err);
    }
    note_parts.push(approval_note(opts));
    note_parts.push(runaway_text);
    note_parts.push(row_fragments_text);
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
        sum = sum.saturating_add(n);
    }
    any.then_some(sum)
}

/// Live-row cost from trace records (PROV-2), fail-closed per the
/// billing rule (computed cost never below provider charge):
/// - invalid (non-finite/negative) prices or no records -> `None`;
/// - ANY record missing input or output tokens -> `None` (the
///   missing side is unknown spend, never silently 0);
/// - cache read + creation tokens price at `max(price_in,
///   price_out)` (providers charge cache creation at ≥ input
///   rate; absent cache fields on a record contribute 0 reported
///   cache tokens — the wire reported none for that step);
/// - both rates 0 (known-free model table) -> explicit `Some(0.0)`.
pub(crate) fn live_cost_usd(
    records: &[crate::trace::TurnTraceRecord],
    price_in: f64,
    price_out: f64,
) -> Option<f64> {
    if !price_in.is_finite() || !price_out.is_finite() || price_in < 0.0 || price_out < 0.0 {
        return None;
    }
    if records.is_empty() {
        return None;
    }
    if price_in == 0.0 && price_out == 0.0 {
        return Some(0.0);
    }
    if records
        .iter()
        .any(|r| r.input_tokens.is_none() || r.output_tokens.is_none())
    {
        return None;
    }
    let cache_rate = price_in.max(price_out);
    let mut cost = 0.0f64;
    for r in records {
        let input = r.input_tokens.unwrap_or(0) as f64;
        let output = r.output_tokens.unwrap_or(0) as f64;
        let cache =
            r.cached_input_tokens.unwrap_or(0) as f64 + r.cache_creation_tokens.unwrap_or(0) as f64;
        cost += input * price_in / 1_000_000.0
            + output * price_out / 1_000_000.0
            + cache * cache_rate / 1_000_000.0;
        // W6 T45: critic spend prices at its own split (prompt at
        // the input rate, completion at the output rate).
        for rev in &r.reviews {
            cost += rev.prompt_tokens as f64 * price_in / 1_000_000.0
                + rev.completion_tokens as f64 * price_out / 1_000_000.0;
        }
    }
    cost.is_finite().then_some(cost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::TurnTraceRecord;

    fn record(
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
        creation: Option<u64>,
    ) -> TurnTraceRecord {
        TurnTraceRecord {
            session_id: "s".into(),
            turn_index: 0,
            step: 0,
            model: "m".into(),
            input_tokens: input,
            cached_input_tokens: cached,
            cache_creation_tokens: creation,
            reasoning_tokens: None,
            output_tokens: output,
            model_latency_ms: None,
            tools: Vec::new(),
            finish_reason: "stop".into(),
            config_hash: String::new(),
            served_provider: String::new(),
            served_model: String::new(),
            reviews: Vec::new(),
        }
    }

    #[test]
    fn cache_tokens_are_priced_at_the_higher_rate() {
        // PROV-2 regression: prompt 100 + output 10, cache read 800
        // + creation 50 must not vanish from the cost.
        let records = vec![record(Some(100), Some(10), Some(800), Some(50))];
        let cost = live_cost_usd(&records, 3.0, 15.0).expect("cost");
        let expected = 100.0 * 3.0 / 1e6 + 10.0 * 15.0 / 1e6 + 850.0 * 15.0 / 1e6;
        assert!(
            (cost - expected).abs() < 1e-12,
            "got {cost} want {expected}"
        );
    }

    #[test]
    fn missing_side_or_bad_prices_leave_cost_unknown() {
        let missing = vec![record(Some(100), None, None, None)];
        assert_eq!(live_cost_usd(&missing, 3.0, 15.0), None);
        let ok = vec![record(Some(100), Some(10), None, None)];
        assert_eq!(live_cost_usd(&ok, f64::NAN, 15.0), None);
        assert_eq!(live_cost_usd(&ok, -1.0, 15.0), None);
        assert_eq!(live_cost_usd(&[], 3.0, 15.0), None);
        // Known-free rates stay an explicit zero.
        assert_eq!(live_cost_usd(&ok, 0.0, 0.0), Some(0.0));
    }
}
