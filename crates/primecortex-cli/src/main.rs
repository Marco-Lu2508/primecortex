//! `primecortex` binary: persistent daily-use CLI.
//!
//! Commands: `run`, `repl`/`chat`, `tui`, `sessions …`, `models`, `doctor`,
//! `voice status`, `memory …`, `skills …`, `schedule …`, plus the existing
//! `eval`/`bench`/`serve`/`acp`.
//!
//! Configuration via env (never flags, never logged):
//!   PRIMECORTEX_BASE_URL (default https://openrouter.ai/api/v1)
//!   PRIMECORTEX_API_KEY  (required for live mode)
//!   PRIMECORTEX_MODEL    (default meta/muse-ember-1.1)
//!   PRIMECORTEX_PROVIDER (default openrouter; use lutzrouter with your router URL)
//!   PRIMECORTEX_REASONING (default max)
//!   PRIMECORTEX_DATA_DIR (session/memory/skills/schedule storage root)
//!
//! Without an API key the binary uses the deterministic fake provider
//! so every command works offline in tests.

use primecortex_acp::AcpServer;
use primecortex_cli::tui::runtime::{TuiRuntime, tui_agent, tui_agent_without_approver};
use primecortex_cli::tui::state::Key as TuiKey;
use primecortex_cli::{
    MEMORY_DB_NAME, SCHEDULE_FILE_NAME, SESSION_DB_NAME, approve_all_approver, data_dir_from_env,
    deny_all_approver, ensure_dir, grep_sessions, open_job_registry, open_memory_store,
    open_session_store, parse_approval_answer, render_jsonl, render_markdown,
    render_transcript_json, resolve_data_dir, skills_dir, stdin_is_terminal, terminal_approver,
};
use primecortex_core::{Agent, AgentConfig, SessionSink, SessionStore, StoreSink};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_orchestrate::JobRegistry;
use primecortex_provider::Provider;
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    LoadedMcp, ToolContext, ToolRegistry, builtin_registry, load_mcp_into, mcp_config_path,
    voice_status,
};
use primecortex_types::{
    MemoryEntry, MemoryKind, Message, PrimeCortexError, Session, SessionId, SkillStatus,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Config / provider resolution
// ---------------------------------------------------------------------------

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Live provider config from env (+ optional `--model` override).
struct LiveConfig {
    base_url: String,
    api_key: String,
    model: String,
    slug: String,
}

fn live_config(model_override: Option<&str>) -> Option<LiveConfig> {
    let key = env_nonempty("PRIMECORTEX_API_KEY")?;
    Some(LiveConfig {
        base_url: env_nonempty("PRIMECORTEX_BASE_URL")
            .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned()),
        api_key: key,
        model: model_override
            .map(str::to_owned)
            .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
            .unwrap_or_else(|| "meta/muse-ember-1.1".to_owned()),
        slug: env_nonempty("PRIMECORTEX_PROVIDER").unwrap_or_else(|| "openrouter".to_owned()),
    })
}

fn live_provider(cfg: &LiveConfig) -> Arc<dyn Provider> {
    Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        model: cfg.model.clone(),
        slug: cfg.slug.clone(),
        retry: RetryConfig::default(),
    }))
}

/// Provider for one role via the routing registry (the single path all
/// surfaces share: run/repl/tui/acp/eval/schedule).
///
/// - `--fake` (or no key and no routing config): registry-fake / direct
///   fake — offline, deterministic.
/// - Routing config present (`--config` / `$PRIMECORTEX_CONFIG`): the
///   registry builds the role's provider (keys from env names in the
///   config, never from the file).
/// - Otherwise: env-live worker → direct OpenAI-compatible provider
///   (unchanged behavior; the default worker route is
///   `meta/muse-ember-1.1`/`max`).
fn pick_provider_for_role(
    model_override: Option<&str>,
    force_fake: bool,
    role: ModelRole,
) -> Arc<dyn Provider> {
    if !force_fake {
        if let Some(cfg) = routing_config_from_env() {
            let registry = ProviderRegistry::new(cfg);
            if let Ok(provider) = registry.provider_for(role) {
                return provider;
            }
            // Broken routing config: fall through to env-live/fake
            // instead of failing every command (doctor reports it).
        }
        if let Some(cfg) = live_config(model_override) {
            return live_provider(&cfg);
        }
    }
    if force_fake {
        // Registry fake has fixed text ("ready"); keep the direct fake
        // for byte-identical offline behavior.
        return Arc::new(FakeProvider::text_only("ready"));
    }
    Arc::new(FakeProvider::text_only("ready"))
}

/// Routing config from `--config`/`$PRIMECORTEX_CONFIG` TOML (if the
/// file exists and parses). Env-live overrides (`PRIMECORTEX_MODEL`,
/// `_BASE_URL`, `_PROVIDER`, `_REASONING`) are layered onto the worker
/// route afterwards so existing env-only setups keep working inside a
/// routed config. `None` = no routing file (env-only path).
fn routing_config(flags: &Flags) -> Option<RoutingConfig> {
    let path = flags
        .config
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from))?;
    let text = std::fs::read_to_string(&path).ok()?;
    let mut cfg = RoutingConfig::from_toml(&text).ok()?;
    apply_env_overrides(&mut cfg);
    Some(cfg)
}

/// Env-only variant for call sites without `Flags` parsed yet (eval /
/// acp read flags first; keep this for the doctor/preview paths).
fn routing_config_from_env() -> Option<RoutingConfig> {
    let path = env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from)?;
    let text = std::fs::read_to_string(&path).ok()?;
    let mut cfg = RoutingConfig::from_toml(&text).ok()?;
    apply_env_overrides(&mut cfg);
    Some(cfg)
}

/// Layer `PRIMECORTEX_MODEL`/`_BASE_URL`/`_PROVIDER`/`_REASONING` onto
/// the worker route of a parsed routing config.
fn apply_env_overrides(cfg: &mut RoutingConfig) {
    let worker = cfg
        .roles
        .entry("worker".to_owned())
        .or_insert_with(|| RoleRoute {
            provider: "openai-compatible".to_owned(),
            model: String::new(),
            fallbacks: Vec::new(),
            reasoning_effort: Some("max".to_owned()),
        });
    if let Some(model) = env_nonempty("PRIMECORTEX_MODEL") {
        worker.model = model;
    }
    if let Some(reasoning) = env_nonempty("PRIMECORTEX_REASONING") {
        worker.reasoning_effort = Some(reasoning);
    }
    // Base URL / slug live on the provider route, not the role route.
    let slug = worker.provider.clone();
    if let Some(route) = cfg.providers.get_mut(&slug) {
        if let Some(base) = env_nonempty("PRIMECORTEX_BASE_URL") {
            route.base_url = base;
        }
        if let Some(provider_slug) = env_nonempty("PRIMECORTEX_PROVIDER") {
            route.slug = provider_slug;
        }
    } else if let Some(base) = env_nonempty("PRIMECORTEX_BASE_URL") {
        // Unknown worker provider in config: nothing safe to rewrite.
        let _ = base;
    }
}

/// Build the compaction service for this invocation when a token
/// budget is configured (`--max-context-tokens` /
/// `$PRIMECORTEX_MAX_CONTEXT_TOKENS` / `$PRIMECORTEX_KEEP_RECENT`).
/// The Compactor resolves through the same registry as the worker
/// (fallback chain ends at the worker route). `None` = disabled.
fn build_compactor(flags: &Flags) -> Option<Arc<primecortex_core::Compactor>> {
    let budget = flags
        .max_context_tokens
        .or_else(|| env_nonempty("PRIMECORTEX_MAX_CONTEXT_TOKENS").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    if budget == 0 {
        return None;
    }
    let keep_recent = flags
        .keep_recent
        .or_else(|| env_nonempty("PRIMECORTEX_KEEP_RECENT").and_then(|v| v.parse().ok()))
        .unwrap_or(6);
    let cfg = if let Some(cfg) = routing_config(flags) {
        cfg
    } else if flags.fake {
        RoutingConfig::fake()
    } else {
        RoutingConfig::default()
    };
    Some(Arc::new(primecortex_core::Compactor::new(
        Arc::new(ProviderRegistry::new(cfg)),
        primecortex_core::CompactionConfig::with_budget(budget, keep_recent),
    )))
}

/// Build the ACP server for this invocation (compactor attached only
/// when a token budget is configured).
fn build_acp_server(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: primecortex_core::AgentConfig,
    cwd: String,
    flags: &Flags,
) -> AcpServer {
    match build_compactor(flags) {
        Some(compactor) => AcpServer::new_with_compactor(provider, tools, cfg, cwd, compactor),
        None => AcpServer::new(provider, tools, cfg, cwd),
    }
}

fn registry() -> Arc<ToolRegistry> {
    Arc::new(builtin_registry())
}

/// Load `<data_dir>/mcp.toml` servers into one registry together with
/// the built-ins. Returns the registry plus the live handle that owns
/// the MCP connections (must outlive every agent turn):
/// - no config file → built-ins only, empty handle, no error;
/// - config present but invalid → hard error from [`load_mcp_into`]
///   propagated by the caller (see the `mcp tools` command path);
/// - individual server connect failures are reported on stderr and
///   recorded in the handle — they never abort the agent.
async fn registry_with_mcp(data: &Path) -> anyhow::Result<(Arc<ToolRegistry>, LoadedMcp)> {
    let mut reg = builtin_registry();
    let loaded = load_mcp_into(data, &mut reg)
        .await
        .map_err(|e| anyhow::anyhow!("load MCP config {}: {e}", mcp_config_path(data).display()))?;
    for (name, report) in &loaded.reports {
        if !report.registered.is_empty() {
            eprintln!(
                "mcp: server {name} registered {} tool(s): {}",
                report.registered.len(),
                report.registered.join(", ")
            );
        }
        for (tool, mode) in &report.skipped {
            eprintln!("mcp: server {name} tool {tool} skipped (exposure {mode:?} not wired)");
        }
    }
    for (name, error) in &loaded.failures {
        eprintln!("mcp: server {name} failed to load: {error}");
    }
    Ok((Arc::new(reg), loaded))
}

fn agent_config(reasoning_override: Option<&str>) -> AgentConfig {
    let reasoning = reasoning_override
        .map(str::to_owned)
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| "max".to_owned());
    AgentConfig {
        reasoning_effort: reasoning,
        ..AgentConfig::default()
    }
}

/// Approval policy for one invocation: `--approve-all` allows gated
/// tools, `--deny-gated` denies, otherwise interactive terminal prompt
/// when stdin is a TTY and silent deny elsewhere (headless-safe).
fn approver_for(approve_all: bool, deny_gated: bool) -> primecortex_core::agent::Approver {
    if approve_all {
        approve_all_approver()
    } else if deny_gated || !stdin_is_terminal() {
        deny_all_approver()
    } else {
        terminal_approver()
    }
}

// ---------------------------------------------------------------------------
// Tiny flag parsing (no clap: prompt text must allow arbitrary words)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Flags {
    positional: Vec<String>,
    cwd: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    data_dir: Option<PathBuf>,
    approve_all: bool,
    deny_gated: bool,
    fake: bool,
    online: bool,
    format: Option<String>,
    at: Option<usize>,
    limit: Option<usize>,
    provider: Option<String>,
    kind: Option<String>,
    score: Option<f32>,
    save: bool,
    interval: Option<u64>,
    max_concurrent: Option<usize>,
    catch_up: Option<String>,
    acp: bool,
    /// Vector recall for `memory recall` (`--vector`): mix cosine
    /// similarity into the hybrid score via the configured embedder.
    vector: bool,
    /// Routing role for this invocation (`--role worker|planner|...`).
    role: Option<String>,
    /// Routing config TOML path (`--config` / `$PRIMECORTEX_CONFIG`).
    config: Option<PathBuf>,
    /// Compaction token budget (`--max-context-tokens`).
    max_context_tokens: Option<usize>,
    /// Newest messages kept verbatim by compaction (`--keep-recent`).
    keep_recent: Option<usize>,
    /// Bounded autonomous mode (`--autonomous`): `run` then iterates
    /// over the multi-line prompt's goals instead of one turn; `repl`
    /// caps turns/tokens/time. See [`flags_autonomous_budget`].
    autonomous: bool,
    /// `--max-turns N` (autonomous/batch turn budget).
    max_turns: Option<usize>,
    /// `--max-tokens N` (autonomous token budget).
    max_tokens: Option<u64>,
    /// `--max-seconds N` (autonomous wall-clock budget / daemon tick).
    max_seconds: Option<u64>,
    /// `--gate-cmd CMD` (autonomous quality gate; exit 0 = passed).
    gate_cmd: Option<String>,
    /// `--output FILE` (batch JSONL destination; `-` = stdout).
    output: Option<String>,
    /// `--heartbeat "id|prompt|seconds"` (daemon start; repeatable).
    heartbeat: Vec<String>,
    /// `--harness` (wave: force the spawned-wave path with bus display).
    harness: bool,
    /// `--focus TEXT` (refine: narrows the reflector's attention).
    focus: Option<String>,
}

fn parse_flags(args: &[String]) -> anyhow::Result<Flags> {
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
                flags.cwd = Some(args.get(i).cloned().unwrap_or_default());
                let _ = &mut take_value;
            }
            "--model" => {
                i += 1;
                flags.model = args.get(i).cloned();
            }
            "--reasoning" => {
                i += 1;
                flags.reasoning = args.get(i).cloned();
            }
            "--data-dir" => {
                i += 1;
                flags.data_dir = args.get(i).map(PathBuf::from);
            }
            "--format" => {
                i += 1;
                flags.format = args.get(i).cloned();
            }
            "--at" => {
                i += 1;
                flags.at = args.get(i).and_then(|v| v.parse().ok());
            }
            "--limit" => {
                i += 1;
                flags.limit = args.get(i).and_then(|v| v.parse().ok());
            }
            "--provider" => {
                i += 1;
                flags.provider = args.get(i).cloned();
            }
            "--kind" => {
                i += 1;
                flags.kind = args.get(i).cloned();
            }
            "--score" | "--eval-score" => {
                i += 1;
                flags.score = args.get(i).and_then(|v| v.parse().ok());
            }
            "--acp" => flags.acp = true,
            "--interval" => {
                i += 1;
                flags.interval = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-concurrent" => {
                i += 1;
                flags.max_concurrent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--catch-up" => {
                i += 1;
                flags.catch_up = args.get(i).cloned();
            }
            "--role" => {
                i += 1;
                flags.role = args.get(i).cloned();
            }
            "--config" => {
                i += 1;
                flags.config = args.get(i).map(PathBuf::from);
            }
            "--max-context-tokens" => {
                i += 1;
                flags.max_context_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--keep-recent" => {
                i += 1;
                flags.keep_recent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--approve-all" => flags.approve_all = true,
            "--deny-gated" => flags.deny_gated = true,
            "--vector" => flags.vector = true,
            "--fake" => flags.fake = true,
            "--online" => flags.online = true,
            "--save" => flags.save = true,
            "--autonomous" => flags.autonomous = true,
            "--harness" => flags.harness = true,
            "--max-turns" => {
                i += 1;
                flags.max_turns = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-tokens" => {
                i += 1;
                flags.max_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-seconds" => {
                i += 1;
                flags.max_seconds = args.get(i).and_then(|v| v.parse().ok());
            }
            "--gate-cmd" => {
                i += 1;
                flags.gate_cmd = args.get(i).cloned();
            }
            "--output" => {
                i += 1;
                flags.output = args.get(i).cloned();
            }
            "--focus" => {
                i += 1;
                flags.focus = args.get(i).cloned();
            }
            "--heartbeat" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    flags.heartbeat.push(v.clone());
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--cwd=") {
                    flags.cwd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--model=") {
                    flags.model = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--reasoning=") {
                    flags.reasoning = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--data-dir=") {
                    flags.data_dir = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--format=") {
                    flags.format = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--at=") {
                    flags.at = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--limit=") {
                    flags.limit = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--provider=") {
                    flags.provider = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--kind=") {
                    flags.kind = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--score=") {
                    flags.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--eval-score=") {
                    flags.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--interval=") {
                    flags.interval = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-concurrent=") {
                    flags.max_concurrent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--catch-up=") {
                    flags.catch_up = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--role=") {
                    flags.role = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--config=") {
                    flags.config = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--max-context-tokens=") {
                    flags.max_context_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--keep-recent=") {
                    flags.keep_recent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-turns=") {
                    flags.max_turns = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-tokens=") {
                    flags.max_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-seconds=") {
                    flags.max_seconds = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--gate-cmd=") {
                    flags.gate_cmd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--output=") {
                    flags.output = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--focus=") {
                    flags.focus = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--heartbeat=") {
                    flags.heartbeat.push(v.to_owned());
                } else if other == "--" {
                    // everything after is positional
                    flags.positional.extend_from_slice(&args[i + 1..]);
                    break;
                } else if other.starts_with("--") {
                    anyhow::bail!("unknown flag: {other}");
                } else {
                    flags.positional.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    if flags.approve_all && flags.deny_gated {
        anyhow::bail!("--approve-all and --deny-gated are mutually exclusive");
    }
    if let Some(role) = &flags.role
        && ModelRole::parse(role).is_none()
    {
        anyhow::bail!(
            "unknown --role {role:?} (expected planner|worker|reviewer|compactor|embedder)"
        );
    }
    Ok(flags)
}

/// Resolved routing role for this invocation (`--role`, else
/// `$PRIMECORTEX_ROLE`, else Worker).
fn flags_role(flags: &Flags) -> ModelRole {
    flags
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

fn data_dir(flags: &Flags) -> PathBuf {
    resolve_data_dir(flags.data_dir.as_deref(), data_dir_from_env().as_deref())
}

fn cwd(flags: &Flags) -> String {
    flags.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map_or_else(|_| ".".to_owned(), |p| p.to_string_lossy().into_owned())
    })
}

/// Autonomous budget from flags (`--max-turns`/`--max-tokens`/
/// `--max-seconds`); unset dimensions stay unbounded. Defaults when
/// `--autonomous` is set without explicit caps: turns unbounded,
/// tokens unbounded, time unbounded — the gate still decides success
/// honestly (a budget is a LIMIT, never a success claim).
fn flags_autonomous_budget(flags: &Flags) -> primecortex_orchestrate::AutonomousBudget {
    primecortex_orchestrate::AutonomousBudget {
        max_turns: flags.max_turns,
        max_tokens: flags.max_tokens,
        max_duration: flags.max_seconds.map(std::time::Duration::from_secs),
    }
}

/// Print one autonomous outcome (stop kind + budget accounting + gate
/// verdict). The gate line is the only success evidence; the budget
/// lines are limits.
fn print_autonomous(out: &primecortex_orchestrate::AutonomousOutcome) {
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

// ---------------------------------------------------------------------------
// Session agent construction (persistence via with_sink)
// ---------------------------------------------------------------------------

/// Session identity used by the sink: title derives from the first user
/// message once known; until then `None`.
fn new_session(provider: &Arc<dyn Provider>, cwd: &str) -> Session {
    Session::new_draft(provider.slug(), provider.default_model(), cwd)
}

struct PersistingSink {
    store: Arc<SessionStore>,
    session: Session,
}

impl SessionSink for PersistingSink {
    fn on_turn(
        &self,
        _session_id: primecortex_types::SessionId,
        history: &[Message],
        _steps: usize,
    ) -> primecortex_types::Result<()> {
        let mut s = self.session.clone();
        if s.title.is_none()
            && let Some(first) = history
                .iter()
                .find(|m| m.role == primecortex_types::Role::User)
        {
            let text = first.plain_text();
            let title: String = text.chars().take(80).collect();
            if !title.is_empty() {
                s.title = Some(title);
            }
        }
        s.updated_at = chrono::Utc::now().timestamp();
        s.state = primecortex_types::SessionState::Idle;
        self.store.save(&s, history)
    }
}

fn build_agent(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    flags: &Flags,
    store: &Arc<SessionStore>,
    session: &Session,
) -> Agent {
    let sink: Arc<dyn SessionSink> = Arc::new(PersistingSink {
        store: Arc::clone(store),
        session: session.clone(),
    });
    let agent = Agent::new(provider, tools, agent_config(flags.reasoning.as_deref()))
        .with_sink(sink)
        .with_approver(approver_for(flags.approve_all, flags.deny_gated));
    // Compaction service (token budget) attaches here so run/repl share
    // it; TUI/ACP attach the same way at their construction sites.
    match build_compactor(flags) {
        Some(compactor) => agent.with_compactor(compactor),
        None => agent,
    }
}

fn print_turn(out: &primecortex_core::TurnOutcome) {
    if !out.text.is_empty() {
        println!("{}", out.text);
    }
    if !out.tools_run.is_empty() {
        println!("[tools: {}]", out.tools_run.join(", "));
    }
    println!(
        "[usage: prompt={} completion={} total={} steps={}]",
        out.usage.prompt_tokens,
        out.usage.completion_tokens,
        out.usage.total(),
        out.steps
    );
}

// ---------------------------------------------------------------------------
// TUI command (`primecortex tui`)
// ---------------------------------------------------------------------------

/// Map a crossterm key event to the pure reducer's [`TuiKey`].
/// Returns `None` for events the TUI ignores (releases, modifiers,
/// mouse, paste, resize — resize is handled by ratatui itself).
fn map_crossterm_key(key: crossterm::event::KeyEvent) -> Option<TuiKey> {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    Some(match key.code {
        // Raw mode delivers Ctrl-C as Char('c') + CONTROL; Ctrl-Q quits
        // the same way. Ctrl-J/K arrive as Enter/vertical-tab on some
        // terminals and are treated as plain chars below.
        KeyCode::Char('c' | 'q') if ctrl => TuiKey::CtrlC,
        KeyCode::Char('t') if ctrl => TuiKey::CtrlT,
        KeyCode::Char('m') if ctrl => TuiKey::Enter, // Ctrl-M == Enter on some terminals
        KeyCode::Char(_) if ctrl => TuiKey::Other,
        KeyCode::Char(c) => TuiKey::Char(c),
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => TuiKey::ShiftEnter,
        KeyCode::Enter => TuiKey::Enter,
        KeyCode::Backspace => TuiKey::Backspace,
        KeyCode::Delete => TuiKey::Delete,
        KeyCode::Left => TuiKey::Left,
        KeyCode::Right => TuiKey::Right,
        KeyCode::Home => TuiKey::Home,
        KeyCode::End => TuiKey::End,
        KeyCode::Up => TuiKey::Up,
        KeyCode::Down => TuiKey::Down,
        KeyCode::PageUp => TuiKey::PageUp,
        KeyCode::PageDown => TuiKey::PageDown,
        KeyCode::Tab => TuiKey::Tab,
        KeyCode::F(5) => TuiKey::F5,
        KeyCode::Esc => TuiKey::Esc,
        _ => TuiKey::Other,
    })
}

/// Map a crossterm mouse event to the pure reducer's
/// [`primecortex_cli::tui::state::MouseKind`] using the renderer's
/// layout constants (header 1 row, session list 28 cols, composer at
/// the bottom above the 1-row status line). Returns `None` outside
/// known panes or for non-wheel/non-click events.
fn map_crossterm_mouse(
    mouse: crossterm::event::MouseEvent,
    state: &primecortex_cli::tui::state::TuiState,
) -> Option<primecortex_cli::tui::state::MouseKind> {
    use crossterm::event::{MouseButton, MouseEventKind};
    use primecortex_cli::tui::render::{
        HEADER_HEIGHT, MAX_COMPOSER_ROWS, SESSION_LIST_WIDTH, composer_height,
    };
    use primecortex_cli::tui::state::MouseKind;
    let (col, row) = (mouse.column, mouse.row);
    let composer_rows = composer_height(state);
    // Terminal height unknown here: the composer occupies the rows
    // above the status line. A click is "composer" when it is in the
    // bottom band (status row excluded) — approximate with the max
    // composer height + borders; clicks there focus the composer,
    // which is harmless anywhere in the bottom band.
    let _ = MAX_COMPOSER_ROWS;
    match mouse.kind {
        MouseEventKind::ScrollUp => Some(MouseKind::ScrollUp),
        MouseEventKind::ScrollDown => Some(MouseKind::ScrollDown),
        MouseEventKind::Down(MouseButton::Left) => {
            let in_session_list = col < SESSION_LIST_WIDTH;
            let in_transcript_band = row > HEADER_HEIGHT;
            if in_session_list && in_transcript_band {
                // Row 0 is the list title/border; first item at row 2
                // (header row 0, border row 1, items from row 2).
                let item_row = row.saturating_sub(2);
                return Some(MouseKind::ClickSession(item_row as usize));
            }
            if !in_transcript_band || composer_rows > 1 {
                // Header clicks and (approximated) bottom-band clicks
                // focus the composer.
                return Some(MouseKind::ClickComposer);
            }
            None
        }
        _ => None,
    }
}

/// `primecortex tui`: session list + streaming transcript + composer +
/// keyboard approvals. Without a TTY (stdin and stdout both checked)
/// this prints one hint line and exits 0 — no panic, no hang, so it is
/// safe to probe from scripts and tests.
async fn cmd_tui(args: &[String]) -> anyhow::Result<()> {
    use crossterm::event::{Event, EventStream};
    use crossterm::execute;
    use crossterm::terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    };
    use futures::StreamExt;
    use std::io::IsTerminal;

    let flags = parse_flags(args)?;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        println!(
            "primecortex tui needs an interactive terminal (stdin/stdout TTY).\n\
             Run it in a terminal, or use `primecortex repl` / `primecortex run` in scripts."
        );
        return Ok(());
    }
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let cwd = cwd(&flags);

    // Optional resume target: first positional may be a session id
    // (same convention as `repl`).
    let mut initial_session: Option<Session> = None;
    let mut initial_history: Vec<Message> = Vec::new();
    if let Some(id_text) = flags.positional.first()
        && let Ok(id) = id_text.parse::<SessionId>()
    {
        match store.resume(id) {
            Ok((session, messages)) => {
                initial_session = Some(session);
                initial_history = messages;
            }
            Err(e) => {
                eprintln!("error: could not resume {id_text}: {e}");
                std::process::exit(1);
            }
        }
    }

    let reasoning = agent_config(flags.reasoning.as_deref()).reasoning_effort;
    // MCP tools are loaded once for the whole TUI session; `_mcp`
    // owns the connections and must outlive every turn (see
    // `registry_with_mcp`). The factory below clones this Arc.
    let (tools_for_factory, _mcp) = registry_with_mcp(&dir).await?;
    let provider_for_factory = Arc::clone(&provider);
    let store_for_factory = Arc::clone(&store);
    let approve_all_flag = flags.approve_all;
    let deny_gated_flag = flags.deny_gated;
    // Live `/model` + `/reasoning` overrides: the factory reads these
    // per turn so slash commands take effect without a restart. The
    // provider is rebuilt when the model changes (key/base/slug from
    // the original entrypoint config); without a live key the fake
    // provider stays and only the session/header label changes.
    let live_overrides: Arc<std::sync::Mutex<(String, String)>> = Arc::new(std::sync::Mutex::new(
        (provider.default_model().to_owned(), reasoning.clone()),
    ));
    let overrides_for_factory = Arc::clone(&live_overrides);
    let reasoning_for_factory = reasoning.clone();
    let fake_requested = flags.fake;
    let compactor_for_factory = build_compactor(&flags);
    let tools_for_factory_clone = Arc::clone(&tools_for_factory);
    let agent_factory: primecortex_cli::tui::runtime::AgentFactory =
        Arc::new(move |session: Session, tx| {
            let registry: Arc<ToolRegistry> = Arc::clone(&tools_for_factory_clone);
            let (model_now, reasoning_now) = overrides_for_factory.lock().map_or_else(
                |_| (session.model.clone(), reasoning_for_factory.clone()),
                |g| g.clone(),
            );
            let turn_provider: Arc<dyn primecortex_provider::Provider> =
                if model_now != provider_for_factory.default_model() && !fake_requested {
                    // Re-resolve through the same registry path as
                    // startup (routing config when present, else the
                    // env-live provider); the factory cannot see Flags,
                    // so routing_config_from_env covers the env case
                    // and live_config the flag case.
                    match routing_config_from_env() {
                        Some(cfg) => {
                            let reg = ProviderRegistry::new(cfg);
                            match reg.provider_for(ModelRole::Worker) {
                                Ok(p) => p,
                                Err(_) => Arc::clone(&provider_for_factory),
                            }
                        }
                        None => match live_config(Some(&model_now)) {
                            Some(cfg) => live_provider(&cfg),
                            None => Arc::clone(&provider_for_factory),
                        },
                    }
                } else {
                    Arc::clone(&provider_for_factory)
                };
            let mut agent = Agent::new(
                turn_provider,
                registry,
                AgentConfig {
                    reasoning_effort: reasoning_now,
                    ..AgentConfig::default()
                },
            );
            if let Some(compactor) = compactor_for_factory.clone() {
                agent = agent.with_compactor(compactor);
            }
            // Flag-driven short-circuits beat the keyboard approver.
            // `tui_agent` installs the async TUI approver, which wins
            // over the sync callback in the agent — so for these two
            // modes the sink/observer wiring is applied through a
            // factory variant without the async approver.
            if deny_gated_flag {
                agent = agent.with_approver(deny_all_approver());
                tui_agent_without_approver(agent, Arc::clone(&store_for_factory), session, tx)
            } else if approve_all_flag {
                agent = agent.with_approver(approve_all_approver());
                tui_agent_without_approver(agent, Arc::clone(&store_for_factory), session, tx)
            } else {
                tui_agent(agent, Arc::clone(&store_for_factory), session, tx)
            }
        });
    let new_session: primecortex_cli::tui::runtime::NewSessionFactory = Arc::new({
        let slug = provider.slug().to_owned();
        let model = provider.default_model().to_owned();
        let session_cwd = cwd.clone();
        move || Session::new_draft(slug.clone(), model.clone(), session_cwd.clone())
    });

    let mut runtime = TuiRuntime::new(
        store,
        cwd,
        agent_factory,
        new_session,
        initial_session,
        initial_history,
    );
    // Seed `/tools` listing + header labels from the real registry
    // (built-ins + any MCP tools loaded above).
    let tool_names: Vec<String> = tools_for_factory
        .definitions()
        .into_iter()
        .map(|d| d.name)
        .collect();
    runtime.set_labels(tool_names, provider.default_model().to_owned(), reasoning);
    runtime.refresh_sessions();

    // Terminal setup: raw mode + alternate screen. Every exit path goes
    // through `restore_terminal` — the loop below cannot panic past it
    // because all fallible calls are `?`-propagated after setup.
    enable_raw_mode().map_err(|e| anyhow::anyhow!("enable raw mode: {e}"))?;
    let mut stdout = std::io::stdout();
    if let Err(e) = execute!(
        stdout,
        EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    ) {
        let _ = disable_raw_mode();
        return Err(anyhow::anyhow!("enter alternate screen: {e}"));
    }
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal =
        ratatui::Terminal::new(backend).map_err(|e| anyhow::anyhow!("create terminal: {e}"))?;

    let loop_result: anyhow::Result<()> = async {
        let mut events = EventStream::new();
        loop {
            terminal
                .draw(|frame| primecortex_cli::tui::render::draw(frame, runtime.state()))
                .map_err(|e| anyhow::anyhow!("draw: {e}"))?;
            if runtime.should_quit() {
                break;
            }
            // Poll keys with a short timeout so streaming deltas still
            // repaint even when EventStream has nothing to say.
            match tokio::time::timeout(std::time::Duration::from_millis(50), events.next()).await {
                Ok(Some(Ok(Event::Key(key)))) => {
                    if let Some(mapped) = map_crossterm_key(key) {
                        runtime.handle_key(mapped);
                    }
                }
                Ok(Some(Ok(Event::Mouse(mouse)))) => {
                    if let Some(mapped) = map_crossterm_mouse(mouse, runtime.state()) {
                        runtime.handle_mouse(mapped);
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
            // Sync slash overrides back into the factory's shared cell.
            if let Some(m) = runtime.model_override() {
                let m = m.to_owned();
                if let Ok(mut g) = live_overrides.lock() {
                    g.0 = m;
                }
            }
            if let Some(r) = runtime.reasoning_override() {
                let r = r.to_owned();
                if let Ok(mut g) = live_overrides.lock() {
                    g.1 = r;
                }
            }
            runtime.poll_worker();
            if runtime.state().running || runtime.state().pending_approval.is_some() {
                // Small settle delay so a burst of deltas coalesces into
                // one redraw instead of flickering per delta.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                runtime.poll_worker();
            }
        }
        Ok(())
    }
    .await;

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    loop_result
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn cmd_run(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex run [--cwd DIR] [--model M] [--reasoning E] [--approve-all|--deny-gated] [--data-dir DIR] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD] \"<prompt>\""
        );
        std::process::exit(2);
    }
    let prompt = flags.positional.join("\n");
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let cwd = cwd(&flags);
    let session = new_session(&provider, &cwd);
    let agent = build_agent(provider, tools, &flags, &store, &session);
    let ctx = ToolContext {
        cwd: cwd.clone(),
        session_id: session.id.to_string(),
    };
    let mut history: Vec<Message> = Vec::new();
    if flags.autonomous {
        // Bounded autonomous mode: each non-empty line of the prompt
        // is one goal turn (same conversation). Budgets are LIMITS;
        // only --gate-cmd exit 0 evidences success.
        let goals: Vec<String> = prompt
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if goals.is_empty() {
            eprintln!("run --autonomous: prompt has no goals (empty lines only)");
            std::process::exit(2);
        }
        let out = primecortex_orchestrate::run_autonomous(
            &agent,
            &mut history,
            goals,
            &ctx,
            flags_autonomous_budget(&flags),
            flags.gate_cmd.clone(),
        )
        .await;
        if !out.last_text.is_empty() {
            println!("{}", out.last_text);
        }
        print_autonomous(&out);
        println!("session: {}", session.id);
        // Exit codes stay honest: budget stop / failed gate are not
        // success. Completed without a gate still exits 0 (the run
        // itself finished cleanly; the gate line above says so).
        let gate_failed = matches!(
            out.gate,
            primecortex_orchestrate::GateOutcome::Failed { .. }
        );
        if !out.completed() || gate_failed {
            std::process::exit(1);
        }
        return Ok(());
    }
    match agent.run_turn(&mut history, prompt, &ctx).await {
        Ok(out) => {
            print_turn(&out);
            println!("session: {}", session.id);
            Ok(())
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

async fn cmd_repl(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let cwd = cwd(&flags);

    // Optional resume target: first positional may be a session id.
    let mut session = new_session(&provider, &cwd);
    let mut history: Vec<Message> = Vec::new();
    if let Some(id_text) = flags.positional.first()
        && let Ok(id) = id_text.parse::<SessionId>()
    {
        match store.resume(id) {
            Ok((loaded, restored)) => {
                session = loaded;
                history = restored;
                println!(
                    "resumed session {} ({} messages)",
                    session.id,
                    history.len()
                );
            }
            Err(e) => {
                eprintln!("error: could not resume {id_text}: {e}");
                std::process::exit(1);
            }
        }
    }

    println!(
        "PrimeCortex {} — provider={} model={} reasoning={} session={} data={}",
        env!("CARGO_PKG_VERSION"),
        provider.slug(),
        provider.default_model(),
        agent_config(flags.reasoning.as_deref()).reasoning_effort,
        session.id,
        dir.display()
    );
    println!("Type a prompt and press Enter. Empty line or Ctrl-C exits.");
    let auto_budget = flags.autonomous.then(|| flags_autonomous_budget(&flags));
    if auto_budget.is_some() {
        println!(
            "[autonomous budgets: turns={} tokens={} seconds={} — limits, not success]",
            flags
                .max_turns
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
            flags
                .max_tokens
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
            flags
                .max_seconds
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
        );
    }

    // `_mcp` owns the MCP connections: it must stay alive for the
    // whole repl session (dropping it closes the servers).
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let agent = build_agent(provider.clone(), tools, &flags, &store, &session);
    let ctx = ToolContext {
        cwd,
        session_id: session.id.to_string(),
    };
    let mut line = String::new();
    let mut auto_turns = 0usize;
    let mut auto_tokens: u64 = 0;
    let auto_start = std::time::Instant::now();
    loop {
        line.clear();
        print!("> ");
        use std::io::Write;
        std::io::stdout().flush().ok();
        if std::io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let text = line.trim();
        if text.is_empty() {
            break;
        }
        // Bounded autonomous budgets (checked BEFORE the turn; a stop
        // here is a LIMIT report, never a success claim).
        if let Some(budget) = &auto_budget {
            if budget.max_turns.is_some_and(|max| auto_turns >= max) {
                println!(
                    "[autonomous: turn budget {} exhausted — repl stopped (a limit, not a result)]",
                    budget.max_turns.expect("checked is_some")
                );
                break;
            }
            if budget.max_tokens.is_some_and(|max| auto_tokens >= max) {
                println!(
                    "[autonomous: token budget {} exhausted at {} reported tokens — repl stopped (a limit, not a result)]",
                    budget.max_tokens.expect("checked is_some"),
                    auto_tokens
                );
                break;
            }
            if budget
                .max_duration
                .is_some_and(|max| auto_start.elapsed() >= max)
            {
                println!(
                    "[autonomous: time budget {}s exhausted — repl stopped (a limit, not a result)]",
                    budget.max_duration.expect("checked is_some").as_secs()
                );
                break;
            }
        }
        match agent.run_turn(&mut history, text.to_owned(), &ctx).await {
            Ok(out) => {
                auto_turns += 1;
                auto_tokens = auto_tokens.saturating_add(out.usage.total());
                print_turn(&out);
            }
            Err(e) => eprintln!("error: {e}"),
        }
    }
    if auto_budget.is_some() {
        println!(
            "[autonomous: session ended after {auto_turns} turn(s), {auto_tokens} reported tokens (budgets are limits; use --gate-cmd with `run` for success evidence)]"
        );
    }
    Ok(())
}

fn parse_session_id(text: &str) -> anyhow::Result<SessionId> {
    text.parse::<SessionId>()
        .map_err(|_| anyhow::anyhow!("invalid session id: {text}"))
}

fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0).map_or_else(
        || ts.to_string(),
        |d| d.format("%Y-%m-%d %H:%M:%S").to_string(),
    )
}

fn cmd_sessions(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;

    match sub {
        "list" => {
            let sessions = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if sessions.is_empty() {
                println!("no sessions yet (data: {})", dir.display());
                return Ok(());
            }
            for s in &sessions {
                println!(
                    "{}  {}  {}  {}  {}",
                    s.id,
                    fmt_ts(s.updated_at),
                    s.provider,
                    s.model,
                    s.title.as_deref().unwrap_or("(untitled)")
                );
            }
            Ok(())
        }
        "show" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions show <id>"))?;
            let id = parse_session_id(&id_text)?;
            let (session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("id:       {}", session.id);
            println!(
                "title:    {}",
                session.title.as_deref().unwrap_or("(untitled)")
            );
            println!("state:    {}", session.state.label());
            println!("provider: {}", session.provider);
            println!("model:    {}", session.model);
            println!("cwd:      {}", session.cwd);
            println!("created:  {}", fmt_ts(session.created_at));
            println!("updated:  {}", fmt_ts(session.updated_at));
            println!("messages: {}", messages.len());
            for (i, m) in messages.iter().enumerate() {
                println!(
                    "[{i}] {}: {}",
                    primecortex_cli::role_label(m.role),
                    m.plain_text().replace('\n', " ")
                );
            }
            Ok(())
        }
        "delete" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions delete <id>"))?;
            let id = parse_session_id(&id_text)?;
            store.delete(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("deleted {id}");
            Ok(())
        }
        "fork" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions fork <id> [--at N]"))?;
            let id = parse_session_id(&id_text)?;
            let (child, copied) = store
                .fork(id, flags.at)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("forked {id} -> {} ({} messages)", child.id, copied.len());
            Ok(())
        }
        "export" => {
            let id_text = flags.positional.first().cloned().ok_or_else(|| {
                anyhow::anyhow!("usage: sessions export <id> [--format md|jsonl|transcript-json]")
            })?;
            let id = parse_session_id(&id_text)?;
            let fmt = flags.format.as_deref().unwrap_or("md");
            let (session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let text = match fmt {
                "md" | "markdown" => render_markdown(&session, &messages),
                "jsonl" => render_jsonl(&session, &messages),
                "transcript-json" | "json" => render_transcript_json(&session, &messages),
                other => {
                    eprintln!("unknown export format: {other} (expected md|jsonl|transcript-json)");
                    std::process::exit(2);
                }
            };
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        "grep" => {
            let query = flags.positional.join(" ");
            if query.trim().is_empty() {
                eprintln!("usage: sessions grep \"<query>\"");
                std::process::exit(2);
            }
            let hits = grep_sessions(&store, &query)?;
            if hits.is_empty() {
                println!("no matches for {query:?}");
                return Ok(());
            }
            for hit in &hits {
                println!(
                    "{} [{}] {}: {}",
                    hit.session_id, hit.index, hit.role, hit.snippet
                );
            }
            Ok(())
        }
        "resume" => {
            // Handled by the async repl path in main dispatch; kept here
            // for a clear message when invoked through this fn.
            eprintln!("usage: primecortex sessions resume <id>  (starts the repl on that session)");
            std::process::exit(2);
        }
        other => {
            eprintln!(
                "unknown sessions subcommand: {other}\nusage: primecortex sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\""
            );
            std::process::exit(2);
        }
    }
}

async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.fake {
        println!("fake provider: model listing unsupported (deterministic fake has no catalogue)");
        println!("default model: fake-model");
        return Ok(());
    }
    // Routed setups list through the registry role provider; env-only
    // setups fall back to the direct live provider (unchanged).
    let provider = if let Some(cfg) = routing_config(&flags) {
        let role = flags_role(&flags);
        let registry = ProviderRegistry::new(cfg);
        match registry.provider_for(role) {
            Ok(p) => p,
            Err(_) => {
                let Some(live) = live_config(flags.model.as_deref()) else {
                    println!(
                        "routing config could not build a provider for role {}",
                        role.as_str()
                    );
                    println!(
                        "default model would be: {}",
                        env_nonempty("PRIMECORTEX_MODEL")
                            .unwrap_or_else(|| "meta/muse-ember-1.1".to_owned())
                    );
                    return Ok(());
                };
                live_provider(&live)
            }
        }
    } else {
        let Some(cfg) = live_config(flags.model.as_deref()) else {
            println!("no API key configured (PRIMECORTEX_API_KEY is unset)");
            println!(
                "set PRIMECORTEX_API_KEY (and PRIMECORTEX_BASE_URL if needed), or pass --fake to see the offline fake."
            );
            println!(
                "default model would be: {}",
                env_nonempty("PRIMECORTEX_MODEL")
                    .unwrap_or_else(|| "meta/muse-ember-1.1".to_owned())
            );
            return Ok(());
        };
        live_provider(&cfg)
    };
    match provider.list_models().await {
        Ok(models) => {
            println!("provider={} ({} models)", provider.slug(), models.len());
            for m in &models {
                match &m.owned_by {
                    Some(owner) => println!("{}  ({owner})", m.id),
                    None => println!("{}", m.id),
                }
            }
            Ok(())
        }
        Err(PrimeCortexError::Unsupported(msg)) => {
            println!("model listing unsupported: {msg}");
            println!("default model: {}", provider.default_model());
            Ok(())
        }
        Err(e) => {
            eprintln!("error listing models: {e}");
            std::process::exit(1);
        }
    }
}

fn cmd_doctor(args: &[String], online: bool) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let base = env_nonempty("PRIMECORTEX_BASE_URL")
        .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned());
    let model = flags
        .model
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
        .unwrap_or_else(|| "meta/muse-ember-1.1".to_owned());
    let slug = env_nonempty("PRIMECORTEX_PROVIDER").unwrap_or_else(|| "openrouter".to_owned());
    let reasoning = flags
        .reasoning
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| "max".to_owned());
    let key_set = env_nonempty("PRIMECORTEX_API_KEY").is_some();
    let role = flags_role(&flags);
    let routed = routing_config(&flags);
    let routing_path = flags
        .config
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from));

    println!("primecortex doctor (offline config check — no model calls)");
    println!("  base_url:  {base}");
    println!("  provider:  {slug}");
    println!("  model:     {model}");
    println!("  reasoning: {reasoning}");
    println!("  role:      {}", role.as_str());
    match &routing_path {
        Some(path) => {
            println!(
                "  config:    {} ({})",
                path.display(),
                if routed.is_some() {
                    "parsed"
                } else {
                    "MISSING/UNPARSEABLE — env-live fallback"
                }
            );
        }
        None => println!("  config:    (none — env-live/fake path)"),
    }
    if let Some(cfg) = &routed {
        for r in ModelRole::all() {
            match cfg.resolve(r) {
                Ok(res) => println!(
                    "  route[{:<9}] {} {} wire={} effort={}",
                    r.as_str(),
                    res.slug,
                    res.model,
                    res.wire.as_str(),
                    res.reasoning_effort.as_deref().unwrap_or("-")
                ),
                Err(e) => println!("  route[{:<9}] ERROR: {e}", r.as_str()),
            }
        }
    }
    let compaction_budget = flags
        .max_context_tokens
        .or_else(|| env_nonempty("PRIMECORTEX_MAX_CONTEXT_TOKENS").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    println!(
        "  compaction: {}",
        if compaction_budget > 0 {
            format!("token budget {compaction_budget} (Compactor role)")
        } else {
            "disabled (legacy hook truncation only)".to_owned()
        }
    );
    println!("  data_dir:  {}", dir.display());
    println!(
        "  api_key:   {}",
        if key_set {
            "set (hidden)"
        } else {
            "NOT SET — live modes fall back to the fake provider"
        }
    );

    // Local store writability probe (creates the data dir when missing).
    match ensure_dir(&dir) {
        Ok(()) => println!("  data_dir:  writable/creatable: yes"),
        Err(e) => println!("  data_dir:  problem: {e}"),
    }
    let session_db = dir.join(SESSION_DB_NAME);
    println!(
        "  session_db: {}",
        if session_db.exists() {
            "present"
        } else {
            "absent (created on first run)"
        }
    );
    let memory_db = dir.join(MEMORY_DB_NAME);
    println!(
        "  memory_db:  {}",
        if memory_db.exists() {
            "present"
        } else {
            "absent (created on first memory use)"
        }
    );
    let schedule = dir.join(SCHEDULE_FILE_NAME);
    println!(
        "  schedule:   {}",
        if schedule.exists() {
            "present"
        } else {
            "absent (no jobs persisted yet)"
        }
    );

    if key_set && online {
        println!(
            "  online:    requested — pass --online explicitly with a key; performing NO model call here (use `primecortex models` to probe the endpoint)"
        );
        println!("  verdict:   config looks complete; endpoint not probed by doctor");
    } else if key_set {
        println!("  online:    skipped (pass --online to allow an endpoint probe via `models`)");
        println!("  verdict:   config complete for live mode (offline check only)");
    } else {
        println!("  online:    skipped (no API key)");
        println!("  verdict:   offline/fake mode ready; set PRIMECORTEX_API_KEY for live turns");
    }
    Ok(())
}

fn cmd_voice(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            // Configuration probe only: env presence + file existence.
            // No model call, no audio read, so this is safe anywhere.
            println!("{}", voice_status().render());
            Ok(())
        }
        other => {
            eprintln!("unknown voice subcommand: {other}\nusage: primecortex voice status");
            std::process::exit(2);
        }
    }
}

/// `primecortex mcp tools|serve [--data-dir DIR] [--cwd DIR]`.
///
/// - `tools`: connect the servers configured in `<data_dir>/mcp.toml`,
///   list their tools (plus the built-ins), exit. No config file →
///   honest "no MCP servers configured" + built-in list, exit 0.
/// - `serve`: expose PrimeCortex's own tools as an MCP server over
///   stdio (stdout is the protocol wire; logs go to stderr). The
///   serve-time `--cwd` roots tool execution; approval-gated tools
///   are refused by the handler (see `mcp_bridge::serve`).
async fn cmd_mcp(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);

    match sub {
        "tools" => {
            let config_path = mcp_config_path(&dir);
            if !config_path.exists() {
                println!(
                    "no MCP servers configured ({} does not exist yet)",
                    config_path.display()
                );
                println!("built-in tools:");
                for def in builtin_registry().definitions() {
                    println!("  {} — {}", def.name, def.description);
                }
                return Ok(());
            }
            let (tools, loaded) = registry_with_mcp(&dir).await?;
            println!("MCP config: {}", config_path.display());
            if loaded.reports.is_empty() && loaded.failures.is_empty() {
                println!("(config present but no servers configured)");
            }
            for (name, report) in &loaded.reports {
                println!("server {name}:");
                for tool in &report.registered {
                    println!("  {tool} (direct)");
                }
                for (tool, mode) in &report.skipped {
                    println!("  {tool} (skipped: exposure {mode:?} not wired)");
                }
                if report.registered.is_empty() && report.skipped.is_empty() {
                    println!("  (no tools advertised)");
                }
            }
            for (name, error) in &loaded.failures {
                println!("server {name}: FAILED — {error}");
            }
            println!("built-in tools:");
            for def in tools
                .definitions()
                .into_iter()
                .filter(|d| !d.name.starts_with("mcp."))
            {
                println!("  {} — {}", def.name, def.description);
            }
            loaded.close().await?;
            Ok(())
        }
        "serve" => {
            let serve_cwd = cwd(&flags);
            eprintln!(
                "primecortex mcp serve: exposing {} built-in tools over stdio (cwd={serve_cwd})",
                builtin_registry().definitions().len()
            );
            let server = primecortex_tools::mcp_bridge::PrimeCortexMcpServer::new(
                Arc::new(builtin_registry()),
                serve_cwd,
            );
            primecortex_tools::mcp_bridge::serve_stdio(server).await?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown mcp subcommand: {other}\nusage: primecortex mcp tools|serve [--data-dir DIR] [--cwd DIR]"
            );
            std::process::exit(2);
        }
    }
}

fn kind_label(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
    }
}

fn parse_kind(text: &str) -> anyhow::Result<MemoryKind> {
    match text.to_lowercase().as_str() {
        "fact" => Ok(MemoryKind::Fact),
        "preference" => Ok(MemoryKind::Preference),
        "lesson" => Ok(MemoryKind::Lesson),
        "procedure" => Ok(MemoryKind::Procedure),
        other => Err(anyhow::anyhow!(
            "unknown memory kind {other:?} (expected fact|preference|lesson|procedure)"
        )),
    }
}

async fn cmd_memory_async(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_memory_store(&dir)?;
    let now = chrono::Utc::now().timestamp();

    match sub {
        "recall" => {
            let query = flags.positional.join(" ");
            let limit = flags.limit.unwrap_or(10);
            let mut q = primecortex_memory::RecallQuery::at(query.clone(), now);
            if flags.vector {
                // Vector recall: embed the query and mix cosine in.
                // Without a configured embedder this stays pure FTS
                // (honest note on stderr, same results as before).
                match primecortex_provider::embeddings::OpenAiEmbedder::from_env() {
                    Some(embedder) => {
                        let text = query.clone();
                        match primecortex_provider::embeddings::Embedder::embed(
                            embedder.as_ref(),
                            &text,
                        )
                        .await
                        {
                            Ok(vector) => {
                                q = q.with_query_vector(vector);
                                q.weights.vector = 0.5;
                            }
                            Err(e) => {
                                eprintln!(
                                    "warning: embedding failed ({e}); falling back to FTS recall"
                                );
                            }
                        }
                    }
                    None => {
                        eprintln!(
                            "warning: --vector set but no embedder configured (set PRIMECORTEX_EMBEDDER=fake or PRIMECORTEX_API_KEY); FTS recall only"
                        );
                    }
                }
            }
            let scored = store
                .recall_scored(&q, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if scored.is_empty() {
                println!("no memories match {query:?}");
                return Ok(());
            }
            for hit in &scored {
                println!(
                    "[{:.2}] {} {} (conf {:.2}): {}",
                    hit.score.total,
                    hit.entry.id,
                    kind_label(hit.entry.kind),
                    hit.entry.confidence,
                    hit.entry.text
                );
            }
            Ok(())
        }
        "add" => {
            // Usage: memory add [--kind fact|preference|lesson|procedure] "<text>"
            // (--kind may appear before or after the text; parse_flags
            // already extracted it into flags.kind.)
            let kind = match &flags.kind {
                Some(k) => parse_kind(k)?,
                None => MemoryKind::Fact,
            };
            let text = flags.positional.join(" ");
            if text.trim().is_empty() {
                eprintln!(
                    "usage: primecortex memory add [--kind fact|preference|lesson|procedure] \"<text>\""
                );
                std::process::exit(2);
            }
            let entry = MemoryEntry::new(kind, text.trim().to_owned());
            let id = store.upsert(&entry).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("stored {id} ({})", kind_label(kind));
            Ok(())
        }
        "lessons" => {
            // All lesson-kind entries, newest first (empty query = recent).
            let q = primecortex_memory::RecallQuery::at("", now);
            let scored = store
                .recall_scored(&q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let lessons: Vec<_> = scored
                .iter()
                .filter(|h| h.entry.kind == MemoryKind::Lesson)
                .collect();
            if lessons.is_empty() {
                println!("no lessons stored yet");
                return Ok(());
            }
            for hit in lessons {
                println!("{}: {}", hit.entry.id, hit.entry.text);
            }
            Ok(())
        }
        "list" => {
            let q = primecortex_memory::RecallQuery::at("", now);
            let scored = store
                .recall_scored(&q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if scored.is_empty() {
                println!("memory is empty");
                return Ok(());
            }
            for hit in &scored {
                println!(
                    "{} {} (conf {:.2}): {}",
                    hit.entry.id,
                    kind_label(hit.entry.kind),
                    hit.entry.confidence,
                    hit.entry.text
                );
            }
            Ok(())
        }
        "embed" => {
            // `memory embed`: backfill missing vectors with the
            // configured embedder (PRIMECORTEX_EMBEDDER=fake offline,
            // else OpenAI-compatible via env). No embedder = honest error.
            let Some(embedder) = primecortex_provider::embeddings::OpenAiEmbedder::from_env()
            else {
                eprintln!(
                    "no embedder configured (set PRIMECORTEX_EMBEDDER=fake for offline, or PRIMECORTEX_API_KEY for the OpenAI-compatible endpoint)"
                );
                std::process::exit(2);
            };
            let done = store
                .backfill_embeddings(embedder.as_ref())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("embedded {done} entries (embedder={})", embedder.slug());
            Ok(())
        }
        other => {
            eprintln!(
                "unknown memory subcommand: {other}\nusage: primecortex memory recall \"<query>\" [--limit N] [--vector]|add [--kind …] \"<text>\"|lessons|list|embed"
            );
            std::process::exit(2);
        }
    }
}

fn load_skills(dir: &Path) -> anyhow::Result<SkillRegistry> {
    let root = skills_dir(dir);
    if !root.exists() {
        return Ok(SkillRegistry::new());
    }
    SkillRegistry::load_dir(&root).map_err(|e| anyhow::anyhow!("{e}"))
}

fn cmd_skills(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);

    match sub {
        "list" => {
            let reg = load_skills(&dir)?;
            if reg.is_empty() {
                println!(
                    "no skills installed ({} does not exist yet)",
                    skills_dir(&dir).display()
                );
                return Ok(());
            }
            for name in reg.names() {
                if let Some(doc) = reg.get(&name) {
                    println!(
                        "{} [{}] {}",
                        doc.name,
                        status_label(doc.status),
                        doc.description
                    );
                }
            }
            Ok(())
        }
        "select" => {
            let prompt = flags.positional.join(" ");
            if prompt.trim().is_empty() {
                eprintln!("usage: primecortex skills select \"<prompt>\"");
                std::process::exit(2);
            }
            let reg = load_skills(&dir)?;
            let picked = reg.select(&prompt);
            if picked.is_empty() {
                println!("no active skill matches {prompt:?}");
                return Ok(());
            }
            for (name, score) in &picked {
                println!("{name} (score {score:.2})");
            }
            Ok(())
        }
        "promote" => {
            // Usage: skills promote <name> [--eval-score E|--score E]
            // Promotes a candidate to active when the given score clears
            // the strict lifecycle threshold (fail-closed, same rule as
            // primecortex-skills::promote_if_better without an incumbent).
            let name = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: skills promote <name> [--score E]"))?;
            let score = flags.score.or_else(|| scan_score(rest));
            let Some(score) = score else {
                eprintln!("pass --score <0..1> (eval score); promotion is refused without one");
                std::process::exit(2);
            };
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let Some(existing) = reg.get(&name).cloned() else {
                eprintln!("skill {name:?} not found under {}", root.display());
                std::process::exit(1);
            };
            let mut skill = existing.to_skill();
            let incumbent = skill.clone();
            let promoted =
                primecortex_skills::promote_if_better(&mut skill, Some(&incumbent), score);
            if !promoted {
                println!(
                    "not promoted: score {score:.2} does not clear threshold {:.2} (or does not beat the incumbent)",
                    primecortex_skills::PROMOTION_THRESHOLD
                );
                return Ok(());
            }
            let mut doc = existing.clone();
            doc.status = SkillStatus::Active;
            doc.eval_score = Some(score);
            reg.save(&root, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("promoted {name} to active (score {score:.2})");
            Ok(())
        }
        "show" => {
            let name = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: skills show <name>"))?;
            let reg = load_skills(&dir)?;
            let Some(doc) = reg.get(&name) else {
                eprintln!("skill {name:?} not found");
                std::process::exit(1);
            };
            print!("{}", render_skill_md(doc));
            Ok(())
        }
        other => {
            eprintln!(
                "unknown skills subcommand: {other}\nusage: primecortex skills list|select \"<prompt>\"|promote <name> --score E|show <name>"
            );
            std::process::exit(2);
        }
    }
}

fn status_label(status: SkillStatus) -> &'static str {
    match status {
        SkillStatus::Active => "active",
        SkillStatus::Candidate => "candidate",
        SkillStatus::Archived => "archived",
    }
}

fn scan_score(args: &[String]) -> Option<f32> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if (a == "--score" || a == "--eval-score") && i + 1 < args.len() {
            return args[i + 1].parse().ok();
        }
        if let Some(v) = a
            .strip_prefix("--score=")
            .or_else(|| a.strip_prefix("--eval-score="))
        {
            return v.parse().ok();
        }
        i += 1;
    }
    None
}

async fn cmd_schedule(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let registry: JobRegistry = open_job_registry(&dir)?;
    let now = chrono::Utc::now();

    match sub {
        "list" => {
            let jobs = registry.list().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            if jobs.is_empty() {
                println!(
                    "no scheduled jobs (persisted in {} — none yet)",
                    dir.join(SCHEDULE_FILE_NAME).display()
                );
                return Ok(());
            }
            for job in &jobs {
                let next = match job.next_run_after(now) {
                    Ok(dt) => dt.to_rfc3339(),
                    Err(_) => "paused-or-never".to_owned(),
                };
                println!(
                    "{}  [{}]  {} ({})  next: {}",
                    job.id,
                    if job.is_paused() { "paused" } else { "active" },
                    job.expression,
                    job.zone,
                    next
                );
            }
            Ok(())
        }
        "next" => {
            let jobs = registry.list().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut best: Option<(String, String)> = None;
            for job in &jobs {
                if let Ok(dt) = job.next_run_after(now) {
                    let when = dt.to_rfc3339();
                    let replace = match &best {
                        None => true,
                        Some((_, best_when)) => when < *best_when,
                    };
                    if replace {
                        best = Some((job.id.clone(), when));
                    }
                }
            }
            match best {
                Some((id, when)) => println!("next run: {id} at {when}"),
                None => println!("no upcoming runs (no active jobs)"),
            }
            Ok(())
        }
        "add" => {
            // Usage: schedule add "<label>" "<cron>" "<zone>" "<prompt>"
            let p = &flags.positional;
            if p.len() < 4 {
                eprintln!(
                    "usage: primecortex schedule add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let job = registry
                .create(primecortex_orchestrate::NewJob::new(
                    p[0].clone(),
                    p[1].clone(),
                    p[2].clone(),
                    p[3..].join(" "),
                ))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created {} ({})", job.id, job.expression);
            Ok(())
        }
        "run" => {
            // Foreground ticker: fire due jobs every --interval seconds
            // (default 30) as agent turns, up to --max-concurrent
            // (default 4) in parallel. Deny-by-default approver
            // (gated tools refused) unless --approve-all is given.
            // Run history persists into schedule.json (last_run/status,
            // rotated to the newest 20 runs per job).
            // Catch-up (--catch-up skip|once|catch-up, default once):
            // slots missed while the ticker was down fire once for the
            // whole stretch instead of bursting or vanishing.
            let interval_secs = flags.interval.unwrap_or(30);
            if interval_secs == 0 {
                eprintln!("schedule run: --interval must be >= 1 second");
                std::process::exit(2);
            }
            let catch_up = match flags.catch_up.as_deref() {
                Some(text) => primecortex_orchestrate::CatchUpPolicy::parse(text)
                    .map_err(|e| anyhow::anyhow!("--catch-up: {e}"))?,
                None => primecortex_orchestrate::CatchUpPolicy::FireOnce,
            };
            let (ticker_tools, _ticker_mcp) = registry_with_mcp(&dir).await?;
            primecortex_cli::run_schedule_ticker(
                registry,
                primecortex_cli::TickerConfig::new(
                    pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags)),
                    ticker_tools,
                    agent_config(flags.reasoning.as_deref()),
                    approver_for(flags.approve_all, flags.deny_gated),
                    cwd(&flags),
                    std::time::Duration::from_secs(interval_secs),
                )
                .with_concurrency(flags.max_concurrent)
                .with_catch_up(catch_up),
            )
            .await?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown schedule subcommand: {other}\nusage: primecortex schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--approve-all|--deny-gated] (foreground ticker; due jobs fire as agent turns, history persists in schedule.json; Ctrl-C stops)"
            );
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// wave / batch / daemon commands (wave 6: messaging, batch, daemon)
// ---------------------------------------------------------------------------

/// One batch record (ShareGPT-shaped JSONL): the prompt that ran, the
/// full message history (user prompt + assistant reply + tool results),
/// and the structured outcome. Written one JSON object per line.
#[derive(Debug, Clone, serde::Serialize)]
struct BatchRecord {
    /// Index of the prompt in the input file (0-based, input order).
    index: usize,
    /// The prompt line that ran.
    prompt: String,
    /// ShareGPT-shaped messages: `[{role, content}, …]` (tool results
    /// use role `tool` with their JSON payload as text).
    messages: Vec<BatchMessage>,
    /// Structured outcome of this task.
    outcome: BatchOutcome,
}

/// One ShareGPT message entry.
#[derive(Debug, Clone, serde::Serialize)]
struct BatchMessage {
    /// `user`, `assistant`, or `tool`.
    role: String,
    /// Message text (tool payloads are stringified JSON).
    content: String,
}

/// Structured per-task outcome for batch records.
#[derive(Debug, Clone, serde::Serialize)]
struct BatchOutcome {
    /// True when the turn finished cleanly.
    completed: bool,
    /// `completed|incomplete|failed`.
    status: String,
    /// Final assistant text (or the error text).
    summary: String,
    /// Tool calls executed during the turn.
    tools_run: Vec<String>,
    /// Provider-reported prompt tokens.
    prompt_tokens: u64,
    /// Provider-reported completion tokens.
    completion_tokens: u64,
    /// Provider-reported total tokens.
    total_tokens: u64,
    /// Wall-clock milliseconds for this task.
    millis: u64,
}

/// Parse a batch prompt file: one task per line, blank lines and
/// `#`-comment lines skipped. Returns the prompts in file order.
fn parse_batch_prompts(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect()
}

/// Build the ShareGPT-shaped message list for one batch task history.
fn batch_messages(history: &[Message]) -> Vec<BatchMessage> {
    let mut out = Vec::with_capacity(history.len());
    for m in history {
        let role = match m.role {
            primecortex_types::Role::System => "system",
            primecortex_types::Role::User => "user",
            primecortex_types::Role::Assistant => "assistant",
            primecortex_types::Role::Tool => "tool",
        };
        let mut text = String::new();
        for part in &m.content {
            match part {
                primecortex_types::ContentPart::Text { text: t } => text.push_str(t),
                primecortex_types::ContentPart::ToolResult { content, .. } => {
                    text.push_str(&serde_json::to_string(content).unwrap_or_default());
                }
                primecortex_types::ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    text.push_str(&format!("{name}({arguments})"));
                }
                primecortex_types::ContentPart::Thinking { text: t } => text.push_str(t),
            }
        }
        out.push(BatchMessage {
            role: role.to_owned(),
            content: text,
        });
    }
    out
}

/// `primecortex batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--data-dir DIR]`
///
/// Runs one prompt per line (blank/`#` lines skipped) in parallel with
/// bounded concurrency (default 4, `0` = unlimited) and writes one
/// structured JSONL record per task (ShareGPT-shaped messages +
/// outcome). `--output -` (default when omitted) writes to stdout.
/// Exit code: 0 when every task completed, 1 otherwise.
async fn cmd_batch(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let Some(file) = flags.positional.first() else {
        eprintln!(
            "usage: primecortex batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--data-dir DIR]"
        );
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("batch: read prompts file {file}: {e}"))?;
    let prompts = parse_batch_prompts(&text);
    if prompts.is_empty() {
        eprintln!("batch: no prompts in {file} (one task per line, blank/# lines skipped)");
        std::process::exit(2);
    }
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let cfg = agent_config(flags.reasoning.as_deref());
    let cwd = cwd(&flags);
    let concurrency = flags.max_concurrent.unwrap_or(4);
    let records = run_batch_tasks(provider, tools, cfg, cwd, prompts, concurrency).await;

    let mut jsonl = String::new();
    let mut all_completed = true;
    for record in &records {
        if !record.outcome.completed {
            all_completed = false;
        }
        let line = serde_json::to_string(record).expect("batch record serializes");
        jsonl.push_str(&line);
        jsonl.push('\n');
    }
    match flags.output.as_deref() {
        None | Some("-") => print!("{jsonl}"),
        Some(path) => {
            std::fs::write(path, &jsonl)
                .map_err(|e| anyhow::anyhow!("batch: write output {path}: {e}"))?;
            eprintln!("batch: wrote {} record(s) to {path}", records.len());
        }
    }
    if !all_completed {
        std::process::exit(1);
    }
    Ok(())
}

/// Internal work item for `run_batch_tasks` (index + prompt).
struct BatchTaskItem {
    index: usize,
    prompt: String,
}

/// Run batch tasks with bounded concurrency; records in input order.
async fn run_batch_tasks(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    prompts: Vec<String>,
    concurrency: usize,
) -> Vec<BatchRecord> {
    let total = prompts.len();
    let items: Vec<BatchTaskItem> = prompts
        .into_iter()
        .enumerate()
        .map(|(index, prompt)| BatchTaskItem { index, prompt })
        .collect();
    // Bounded concurrency via a semaphore; unlimited when 0.
    let semaphore = Arc::new(tokio::sync::Semaphore::new(if concurrency == 0 {
        usize::MAX
    } else {
        concurrency
    }));
    let mut handles = Vec::with_capacity(total);
    for task in items {
        let provider = Arc::clone(&provider);
        let tools = Arc::clone(&tools);
        let cfg = cfg.clone();
        let cwd = cwd.clone();
        let semaphore = Arc::clone(&semaphore);
        handles.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore open");
            run_one_batch_task(provider, tools, cfg, cwd, task).await
        }));
    }
    let mut records = Vec::with_capacity(total);
    for handle in handles {
        match handle.await {
            Ok(record) => records.push(record),
            Err(e) => records.push(BatchRecord {
                index: records.len(),
                prompt: String::new(),
                messages: Vec::new(),
                outcome: BatchOutcome {
                    completed: false,
                    status: "failed".to_owned(),
                    summary: format!("batch task panicked: {e}"),
                    tools_run: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: 0,
                    millis: 0,
                },
            }),
        }
    }
    // Handles complete out of order under concurrency; restore input order.
    records.sort_by_key(|r| r.index);
    records
}

/// Run one batch task to a structured record.
async fn run_one_batch_task(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    task: BatchTaskItem,
) -> BatchRecord {
    let started = std::time::Instant::now();
    let agent = Agent::new(provider, tools, cfg);
    let ctx = ToolContext {
        cwd,
        session_id: format!("batch-{}", task.index),
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = agent
        .run_turn(&mut history, task.prompt.clone(), &ctx)
        .await;
    let millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let structured = match outcome {
        Ok(out) => BatchOutcome {
            completed: out.finished_cleanly,
            status: if out.finished_cleanly {
                "completed"
            } else {
                "incomplete"
            }
            .to_owned(),
            summary: out.text,
            tools_run: out.tools_run,
            prompt_tokens: out.usage.prompt_tokens,
            completion_tokens: out.usage.completion_tokens,
            total_tokens: out.usage.total(),
            millis,
        },
        Err(e) => BatchOutcome {
            completed: false,
            status: "failed".to_owned(),
            summary: e.to_string(),
            tools_run: Vec::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            millis,
        },
    };
    BatchRecord {
        index: task.index,
        prompt: task.prompt,
        messages: batch_messages(&history),
        outcome: structured,
    }
}

/// `primecortex wave <label=goal> [<label=goal> …] [--fake] [--data-dir DIR]`
///
/// Runs the child goals concurrently on the spawned-wave path (message
/// bus attached) and prints one outcome line per child plus the bus
/// transcript. Steering from the CLI is available to library callers
/// via `WaveHandle::steer`; the CLI shows the bus log so sibling/parent
/// messages are visible, never hidden.
async fn cmd_wave(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex wave <label=goal> [<label=goal> …] [--fake] [--data-dir DIR] [--cwd DIR]"
        );
        std::process::exit(2);
    }
    let mut tasks = Vec::new();
    for (i, spec) in flags.positional.iter().enumerate() {
        match spec.split_once('=') {
            Some((label, goal)) if !label.trim().is_empty() && !goal.trim().is_empty() => {
                tasks.push(primecortex_orchestrate::ChildTask {
                    label: label.trim().to_owned(),
                    goal: goal.trim().to_owned(),
                });
            }
            _ => {
                eprintln!(
                    "wave: argument {spec:?} is not <label=goal> (position {})",
                    i + 1
                );
                std::process::exit(2);
            }
        }
    }
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let bus = primecortex_orchestrate::MessageBus::new();
    let handle = primecortex_orchestrate::run_wave_spawned(
        provider,
        tools,
        agent_config(flags.reasoning.as_deref()),
        cwd(&flags),
        tasks,
        tokio_util::sync::CancellationToken::new(),
        primecortex_orchestrate::WaveConfig::unbounded(),
        bus.clone(),
    );
    println!(
        "wave: {} child(ren) running: {}",
        handle.labels().len(),
        handle.labels().join(", ")
    );
    let outcomes = handle.join().await;
    let mut all_ok = true;
    for outcome in &outcomes {
        if !outcome.ok() {
            all_ok = false;
        }
        println!(
            "{}: [{}] {}",
            outcome.label,
            outcome.status.kind(),
            outcome.summary.replace('\n', " ")
        );
    }
    let log = bus.log();
    if log.is_empty() {
        println!("wave: bus transcript empty (no inter-agent messages this run)");
    } else {
        println!("wave: bus transcript ({} message(s)):", log.len());
        for msg in &log {
            println!("  #{} {} -> {}: {}", msg.seq, msg.from, msg.to, msg.text);
        }
    }
    if !all_ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `primecortex daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--heartbeat \"id|prompt|seconds\"]`
///
/// - `start`: detach a `daemon run` child (own log + PID file in the
///   data dir, no systemd). `--heartbeat` specs are appended to the
///   daemon heartbeats file before spawning.
/// - `status`: PID liveness probe + log/heartbeat inventory.
/// - `stop`: SIGTERM (then SIGKILL after grace) to the recorded PID.
/// - `attach`: follow the daemon log until interrupted (Ctrl-C) —
///   log following, not a bidirectional terminal.
/// - `run` (internal): the detached keep-alive loop body.
async fn cmd_daemon(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let paths = primecortex_orchestrate::DaemonPaths::new(dir.clone());
    match sub {
        "start" => {
            // Append operator heartbeats first (validated strictly).
            if !flags.heartbeat.is_empty() {
                let mut all = primecortex_orchestrate::load_heartbeats(&paths).unwrap_or_default();
                for spec in &flags.heartbeat {
                    let hb = primecortex_orchestrate::parse_heartbeat_spec(spec).ok_or_else(|| {
                        anyhow::anyhow!(
                            "daemon start: bad --heartbeat {spec:?} (expected \"id|prompt|seconds\")"
                        )
                    })?;
                    all.push(hb);
                }
                primecortex_orchestrate::save_heartbeats(&paths, &all)
                    .map_err(|e| anyhow::anyhow!("daemon start: save heartbeats: {e}"))?;
            }
            let status = primecortex_orchestrate::daemon_status(&paths);
            if status.alive {
                println!(
                    "daemon already running (pid {}) — stop it first to restart",
                    status.pid.expect("alive implies pid")
                );
                return Ok(());
            }
            let interval = flags.interval.unwrap_or(5);
            if interval == 0 {
                anyhow::bail!("daemon start: --interval must be >= 1 second");
            }
            let pid = primecortex_orchestrate::spawn_daemon(&paths, interval)
                .map_err(|e| anyhow::anyhow!("daemon start: spawn failed: {e}"))?;
            println!(
                "daemon started (pid {pid}, log {}, pid-file {})",
                paths.log_file().display(),
                paths.pid_file().display()
            );
            Ok(())
        }
        "status" => {
            let st = primecortex_orchestrate::daemon_status(&paths);
            if let Some(pid) = st.pid {
                if st.alive {
                    println!("daemon: running (pid {pid})");
                } else {
                    println!(
                        "daemon: stale pid file (pid {pid} not alive) — run `primecortex daemon stop` to clean up"
                    );
                }
            } else {
                println!(
                    "daemon: not running (no pid file at {})",
                    paths.pid_file().display()
                );
            }
            println!(
                "  log: {} (exists: {})",
                st.log_file.display(),
                st.log_exists
            );
            println!("  heartbeats: {}", st.heartbeats);
            Ok(())
        }
        "stop" => match primecortex_orchestrate::stop_daemon(&paths) {
            Ok(Some(pid)) => {
                println!("daemon stopped (pid {pid})");
                Ok(())
            }
            Ok(None) => {
                println!("daemon: not running (nothing to stop)");
                Ok(())
            }
            Err(e) => anyhow::bail!("daemon stop: {e}"),
        },
        "attach" => {
            let st = primecortex_orchestrate::daemon_status(&paths);
            match st.pid {
                Some(pid) if st.alive => println!(
                    "[daemon attach: pid {pid}, following {}; Ctrl-C detaches]",
                    st.log_file.display()
                ),
                Some(pid) => println!(
                    "[daemon attach: pid {pid} is stale; showing the log tail anyway (Ctrl-C detaches)]"
                ),
                None => println!(
                    "[daemon attach: no daemon pid file; showing the log (Ctrl-C detaches)]"
                ),
            }
            let mut offset: u64 = 0;
            loop {
                let (lines, next) =
                    primecortex_orchestrate::follow_log_once(&paths.log_file(), offset)
                        .map_err(|e| anyhow::anyhow!("daemon attach: read log: {e}"))?;
                offset = next;
                for line in &lines {
                    println!("{line}");
                }
                use std::io::Write;
                std::io::stdout().flush().ok();
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        "run" => {
            let interval_secs = flags.interval.unwrap_or(5).max(1);
            let provider =
                pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            primecortex_orchestrate::run_daemon_loop(
                paths,
                std::time::Duration::from_secs(interval_secs),
                provider,
                tools,
                agent_config(flags.reasoning.as_deref()),
                cwd(&flags),
            )
            .await
            .map_err(|e| anyhow::anyhow!("daemon run: {e}"))?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown daemon subcommand: {other}\nusage: primecortex daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--heartbeat \"id|prompt|seconds\"]"
            );
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------
// harness / refine commands (wave 6.5: continual harness + /refine)
// ---------------------------------------------------------------------------

/// `primecortex harness list|show <kind> [key]|rollback <audit-id>|audit`
///
/// Views/edits the continual-harness state in `<data-dir>/harness/`
/// (prompt notes ρ, memory M, skills K, subagent specs G) through the
/// audited CRUD surface of `primecortex-core::HarnessState`. The base
/// prompt (ρ₀) is shown read-only; every mutation path refuses it.
/// `rollback <id>` restores the state recorded in that audit entry.
fn cmd_harness(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let harness =
        primecortex_core::HarnessState::open(&dir).map_err(|e| anyhow::anyhow!("harness: {e}"))?;
    match sub {
        "list" => {
            println!(
                "base_prompt (ρ₀, immutable): {}",
                harness
                    .base_prompt()
                    .map_err(|e| anyhow::anyhow!("harness: {e}"))?
                    .replace('\n', " ")
            );
            let notes = harness
                .list_prompt_notes()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            println!("prompt_notes ({}): {}", notes.len(), notes.join(", "));
            let memory = harness
                .list_memory()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            let keys: Vec<String> = memory.keys().cloned().collect();
            println!("memory ({}): {}", keys.len(), keys.join(", "));
            let skills = harness
                .list_skills()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            println!("skills ({}): {}", skills.len(), skills.join(", "));
            let subs = harness
                .list_subagents()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            let labels: Vec<String> = subs.keys().cloned().collect();
            println!("subagents ({}): {}", labels.len(), labels.join(", "));
            println!("(state: {})", harness.root().display());
            Ok(())
        }
        "show" => {
            let kind_text = flags.positional.first().cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: harness show <prompt_notes|memory|skills|subagents|base_prompt> [key]"
                )
            })?;
            let kind = primecortex_core::ComponentKind::parse(&kind_text).ok_or_else(|| {
                anyhow::anyhow!("harness show: unknown kind {kind_text:?} (expected prompt_notes|memory|skills|subagents|base_prompt)")
            })?;
            if kind == primecortex_core::ComponentKind::BasePrompt {
                println!(
                    "{}",
                    harness
                        .base_prompt()
                        .map_err(|e| anyhow::anyhow!("harness: {e}"))?
                );
                return Ok(());
            }
            let key = flags
                .positional
                .get(1)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: harness show {kind_text} <key>"))?;
            match harness
                .read(kind, &key)
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?
            {
                Some(value) => println!("{value}"),
                None => {
                    println!("(no {} entry {key:?})", kind.as_str());
                }
            }
            Ok(())
        }
        "rollback" => {
            let id = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: harness rollback <audit-id>"))?;
            let entry = harness
                .rollback(&id, "cli:harness-rollback")
                .map_err(|e| anyhow::anyhow!("harness rollback: {e}"))?;
            println!(
                "rolled back {} ({} {} {}): {}",
                entry.id,
                entry.kind.as_str(),
                entry.op.as_str(),
                entry.key,
                entry.outcome
            );
            Ok(())
        }
        "audit" => {
            let log = harness
                .audit_log()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            if log.is_empty() {
                println!("(audit log empty — no harness mutations yet)");
                return Ok(());
            }
            for entry in &log {
                println!(
                    "#{} {} {} {} {} trigger={} outcome={} at {}",
                    entry.id,
                    entry.kind.as_str(),
                    entry.op.as_str(),
                    entry.key,
                    entry.timestamp,
                    entry.trigger,
                    entry.outcome,
                    entry.timestamp
                );
            }
            Ok(())
        }
        other => {
            eprintln!(
                "unknown harness subcommand: {other}\nusage: primecortex harness list|show <kind> [key]|rollback <audit-id>|audit"
            );
            std::process::exit(2);
        }
    }
}

/// `primecortex refine [--focus TEXT]` — two-phase harness refinement.
///
/// **Plan** runs one reflector turn (proposes the smallest relevant
/// edit, applies nothing). **Apply** runs immediately after at this
/// turn boundary and applies exactly the proposed edit through the
/// audited harness CRUD (trigger `refine:apply`). Both phases are
/// printed; the audit log records the apply. Without a parseable
/// proposal the command exits 1 honestly (nothing applied).
async fn cmd_refine(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let harness = primecortex_core::HarnessState::open(&dir)
        .map_err(|e| anyhow::anyhow!("refine: open harness: {e}"))?;
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let agent = primecortex_core::reflector_agent(provider, tools);
    let cwd = cwd(&flags);
    let ctx = primecortex_tools::ToolContext {
        cwd,
        session_id: "refine".to_owned(),
    };
    let mut history: Vec<primecortex_types::Message> = Vec::new();
    let mut refiner = primecortex_core::Refiner::new();
    let focus = flags
        .focus
        .clone()
        .unwrap_or_else(|| flags.positional.join(" "));
    let focusarg = if focus.trim().is_empty() {
        None
    } else {
        Some(focus.trim().to_owned())
    };
    let plan = refiner
        .plan(&agent, &mut history, &ctx, focusarg.as_deref())
        .await
        .map_err(|e| anyhow::anyhow!("refine plan: {e}"))?;
    println!("[refine:plan] {}", plan.detail.trim().replace('\n', " | "));
    let Some(edit) = plan.edit.clone() else {
        println!("[refine] no parseable edit proposed — nothing applied (honest no-op)");
        std::process::exit(1);
    };
    println!(
        "[refine:plan] proposed {} {} := {}",
        edit.kind.as_str(),
        edit.key,
        edit.value
    );
    let applied = refiner
        .apply_pending(&harness)
        .map_err(|e| anyhow::anyhow!("refine apply: {e}"))?;
    println!(
        "[refine:apply] {} (audit: {})",
        applied.detail,
        applied.audit_id.as_deref().unwrap_or("(none)")
    );
    Ok(())
}

const USAGE: &str = "usage: primecortex <command> [options]\n\
  run \"<prompt>\" [--cwd DIR] [--model M] [--reasoning E] [--role R] [--config FILE] [--max-context-tokens N] [--keep-recent N] [--approve-all|--deny-gated] [--data-dir DIR] [--fake] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD]\n\
  repl|chat [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--max-context-tokens N] [--data-dir DIR]   (alias: sessions resume <id>)\
  tui [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--max-context-tokens N] [--data-dir DIR] [--approve-all|--deny-gated] [--fake]   (needs a TTY)\n\
  sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\"\n\
  models [--provider …] [--model M]\n\
  doctor [--online] [--data-dir DIR]\n\
  voice status   (STT/TTS configuration probe; no model calls)\n\
  mcp tools|serve [--data-dir DIR] [--cwd DIR]   (list MCP servers from <data-dir>/mcp.toml, or expose tools as MCP server over stdio)\n\
  memory recall \"<query>\" [--limit N]|add [--kind fact|preference|lesson|procedure] \"<text>\"|lessons|list\n\
  skills list|select \"<prompt>\"|promote <name> --score E|show <name>\n\
  schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--max-concurrent N] [--catch-up skip|once|catch-up] [--approve-all|--deny-gated] [--data-dir DIR] [--fake]\n\
    wave <label=goal> [<label=goal> …] [--fake] [--cwd DIR] [--data-dir DIR]   (parallel subagents; bus transcript printed)\n\
  batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--cwd DIR] [--data-dir DIR]   (one prompt per line → JSONL)\n\
  daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--heartbeat \"id|prompt|seconds\"]   (detached keep-alive; no systemd)\n\
  harness list|show <kind> [key]|rollback <audit-id>|audit [--data-dir DIR]   (continual harness CRUD; base prompt immutable)\n\
  refine [--focus TEXT] [--fake] [--cwd DIR] [--data-dir DIR]   (two-phase harness refinement: plan + apply)\n\
  eval|bench|serve [--acp] [...flags]|acp [...flags]   (ACP stdio server; Dirigent launches `serve --acp`)\n\
Env: PRIMECORTEX_BASE_URL, PRIMECORTEX_API_KEY, PRIMECORTEX_MODEL, PRIMECORTEX_PROVIDER, PRIMECORTEX_REASONING, PRIMECORTEX_DATA_DIR, PRIMECORTEX_CONFIG, PRIMECORTEX_ROLE, PRIMECORTEX_MAX_CONTEXT_TOKENS, PRIMECORTEX_KEEP_RECENT, PRIMECORTEX_EMBEDDER, PRIMECORTEX_EMBEDDING_MODEL";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let command = argv.first().map(String::as_str).unwrap_or("repl");
    let args: &[String] = if argv.is_empty() { &[] } else { &argv[1..] };
    // ACP mode: stdout is the JSON-RPC wire, so logs MUST go to stderr.
    let acp_mode = matches!(command, "acp" | "serve");
    let subscriber = tracing_subscriber::fmt().with_env_filter("primecortex=info");
    if acp_mode {
        subscriber.with_writer(std::io::stderr).init();
    } else {
        subscriber.init();
    }

    match command {
        "run" => cmd_run(args).await?,
        "repl" | "chat" => cmd_repl(args).await?,
        "tui" => cmd_tui(args).await?,
        "eval" | "bench" => {
            let flags = parse_flags(args)?;
            let provider =
                pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
            let cfg = agent_config(flags.reasoning.as_deref());
            let cwd = cwd(&flags);
            let scenarios = Scenario::builtin();
            let report = run_scenarios(provider, registry(), cfg, cwd, &scenarios).await;
            for s in &report.scores {
                println!("{}: score={:.3} ({} ms)", s.name, s.score, s.millis);
            }
            println!("mean: {:.3}", report.mean);
            if report.mean < 0.5 {
                std::process::exit(1);
            }
        }
        "serve" | "acp" => {
            // Real ACP agent: newline-delimited JSON-RPC over stdio
            // (Dirigent / agent-client-protocol v1). stdout is the
            // wire — nothing else may print there.
            //
            // Dirigent launches `primecortex serve --acp`; the bare
            // `primecortex acp` spelling stays valid. `--acp` after
            // `serve` is therefore accepted (and ignored beyond
            // selecting this mode, which both spellings share).
            let flags = parse_flags(args)?;
            let provider =
                pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
            let cfg = agent_config(flags.reasoning.as_deref());
            let cwd = cwd(&flags);
            eprintln!(
                "PrimeCortex ACP ready (provider={}, model={}); serving JSON-RPC on stdin/stdout",
                provider.slug(),
                provider.default_model()
            );
            // Durable sessions: attach the data-dir session store so
            // session/load + resume replay history after a restart.
            // MCP tools from <data-dir>/mcp.toml join the registry;
            // `_mcp` owns the connections for the server's lifetime.
            let data = data_dir(&flags);
            let store = open_session_store(&data)?;
            let (tools, _mcp) = registry_with_mcp(&data).await?;
            let server = Arc::new(
                build_acp_server(provider, tools, cfg, cwd, &flags).with_session_store(store),
            );
            primecortex_acp::serve_stdio(server).await?;
        }
        "sessions" => {
            if args.first().map(String::as_str) == Some("resume") {
                // `sessions resume <id>` == `repl <id>`.
                let rest: &[String] = &args[1..];
                cmd_repl(rest).await?;
            } else {
                cmd_sessions(args)?;
            }
        }
        "models" => cmd_models(args).await?,
        "doctor" => {
            let online = args.iter().any(|a| a == "--online");
            cmd_doctor(args, online)?;
        }
        "voice" => cmd_voice(args)?,
        "mcp" => cmd_mcp(args).await?,
        "memory" => cmd_memory_async(args).await?,
        "skills" => cmd_skills(args)?,
        "schedule" => cmd_schedule(args).await?,
        "wave" => cmd_wave(args).await?,
        "batch" => cmd_batch(args).await?,
        "daemon" => cmd_daemon(args).await?,
        "harness" => cmd_harness(args)?,
        "refine" => cmd_refine(args).await?,
        "--help" | "-h" | "help" => println!("{USAGE}"),
        other => {
            eprintln!("unknown command: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }
    let _ = parse_approval_answer(None); // exercised by lib tests; keeps import honest
    let _ = StoreSink::new; // re-exported sink type stays linked for docs
    Ok(())
}
