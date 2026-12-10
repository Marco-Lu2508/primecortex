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
    LoadedMcp, Tool, ToolContext, ToolRegistry, VoiceSpeakTool, builtin_registry, load_mcp_into,
    mcp_config_path, voice_status,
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
    // Self-Refine rounds: PRIMECORTEX_SELF_REFINE env (flag overrides
    // are layered by callers via with_self_refine).
    let self_refine_rounds = env_nonempty("PRIMECORTEX_SELF_REFINE")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(primecortex_core::MAX_SELF_REFINE_ROUNDS);
    AgentConfig {
        reasoning_effort: reasoning,
        self_refine_rounds,
        ..AgentConfig::default()
    }
}

/// Layer the `--self-refine N` flag onto an [`AgentConfig`]
/// (clamped to the core hard cap).
fn with_self_refine(mut cfg: AgentConfig, rounds: Option<usize>) -> AgentConfig {
    if let Some(n) = rounds {
        cfg.self_refine_rounds = n.min(primecortex_core::MAX_SELF_REFINE_ROUNDS);
    }
    cfg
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
    /// Routing role for this invocation (`--role worker|planner|...`).
    role: Option<String>,
    /// Vector recall for `memory recall` (`--vector`): mix cosine
    /// similarity into the hybrid score via the configured embedder.
    vector: bool,
    /// Web server port (`--port`, `primecortex web`).
    port: Option<u16>,
    /// Web server bind host (`--host`, `primecortex web`).
    host: Option<String>,
    /// Self-Refine rounds (`--self-refine N`, core option; clamped 0..=8).
    self_refine: Option<usize>,
    /// Delegation depth cap (`--delegation-depth N` for `web`, 1..=8).
    delegation_depth: Option<u8>,
    /// Voice output path (`--out`, `voice speak`).
    out: Option<String>,
    /// Routing config TOML path (`--config` / `$PRIMECORTEX_CONFIG`).
    config: Option<PathBuf>,
    /// Compaction token budget (`--max-context-tokens`).
    max_context_tokens: Option<usize>,
    /// Newest messages kept verbatim by compaction (`--keep-recent`).
    keep_recent: Option<usize>,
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
            "--port" => {
                i += 1;
                flags.port = args.get(i).and_then(|v| v.parse().ok());
            }
            "--host" => {
                i += 1;
                flags.host = args.get(i).cloned();
            }
            "--out" => {
                i += 1;
                flags.out = args.get(i).cloned();
            }
            "--self-refine" => {
                i += 1;
                flags.self_refine = args.get(i).and_then(|v| v.parse().ok());
            }
            "--delegation-depth" => {
                i += 1;
                flags.delegation_depth = args.get(i).and_then(|v| v.parse().ok());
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
                } else if let Some(v) = other.strip_prefix("--port=") {
                    flags.port = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--host=") {
                    flags.host = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--out=") {
                    flags.out = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--self-refine=") {
                    flags.self_refine = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--delegation-depth=") {
                    flags.delegation_depth = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--config=") {
                    flags.config = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--max-context-tokens=") {
                    flags.max_context_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--keep-recent=") {
                    flags.keep_recent = v.parse().ok();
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
    let agent = Agent::new(
        provider,
        tools,
        with_self_refine(agent_config(flags.reasoning.as_deref()), flags.self_refine),
    )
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
            "usage: primecortex run [--cwd DIR] [--model M] [--reasoning E] [--approve-all|--deny-gated] [--data-dir DIR] \"<prompt>\""
        );
        std::process::exit(2);
    }
    let prompt = flags.positional.join(" ");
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

    // `_mcp` owns the MCP connections: it must stay alive for the
    // whole repl session (dropping it closes the servers).
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let agent = build_agent(provider.clone(), tools, &flags, &store, &session);
    let ctx = ToolContext {
        cwd,
        session_id: session.id.to_string(),
    };
    let mut line = String::new();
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
        match agent.run_turn(&mut history, text.to_owned(), &ctx).await {
            Ok(out) => print_turn(&out),
            Err(e) => eprintln!("error: {e}"),
        }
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

async fn cmd_voice(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            // Configuration probe only: env presence + file existence
            // + real TTS backend detection. No model call, no audio
            // read, so this is safe anywhere.
            println!("{}", voice_status().render());
            Ok(())
        }
        "speak" => {
            // `primecortex voice speak "<text>" [--out PATH] [--cwd DIR]`
            let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
            let flags = parse_flags(rest)?;
            let text = flags.positional.join(" ");
            if text.trim().is_empty() {
                eprintln!("usage: primecortex voice speak \"<text>\" [--out PATH] [--cwd DIR]");
                std::process::exit(2);
            }
            let output_path = flags.out.clone().unwrap_or_else(|| "speak.wav".to_owned());
            let workdir = cwd(&flags);
            let tool = VoiceSpeakTool::new();
            let ctx = ToolContext {
                cwd: workdir.clone(),
                session_id: "voice-speak-cli".to_owned(),
            };
            match tool
                .run(
                    &ctx,
                    serde_json::json!({"text": text, "output_path": output_path}),
                )
                .await
            {
                Ok(out) => {
                    println!(
                        "voice.speak: backend={} bin={} bytes={} path={} wav_magic_ok={}",
                        out.content["backend"],
                        out.content["bin"],
                        out.content["bytes"],
                        out.content["output_path"],
                        out.content["wav_magic_ok"]
                    );
                    Ok(())
                }
                Err(PrimeCortexError::Unsupported(msg)) => {
                    eprintln!("voice.speak unsupported: {msg}");
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("voice.speak error: {e}");
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!(
                "unknown voice subcommand: {other}\nusage: primecortex voice status|voice speak \"<text>\" [--out PATH]"
            );
            std::process::exit(2);
        }
    }
}

/// `primecortex web [--port N] [--host ADDR] [--data-dir DIR] [--cwd DIR] [--fake]`.
///
/// Serves the embedded web UI plus the session/chat SSE API and the
/// OpenAI-compatible `/v1/*` endpoints from this binary. Binds
/// `127.0.0.1` by default; a non-loopback `--host` warns loudly.
/// `PRIMECORTEX_WEB_TOKEN` gates `/api/*` and `/v1/*` when set.
/// There is no HTTPS in the binary — a reverse proxy belongs in
/// front for anything beyond loopback.
async fn cmd_web(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let workdir = cwd(&flags);
    let token = primecortex_cli::web::web_token_from_env();
    let web_cfg = with_self_refine(agent_config(flags.reasoning.as_deref()), flags.self_refine);
    let remote_hub = Arc::new(primecortex_cli::web::RemoteHub::new());
    let runner = Arc::new(
        primecortex_cli::web::AgentTurnRunner::new(
            Arc::clone(&provider),
            tools.clone(),
            web_cfg.clone(),
        )
        .with_store(Arc::clone(&store))
        .with_remote(remote_hub.clone()),
    );
    let assistants: Arc<primecortex_orchestrate::AssistantStore> = Arc::new(
        primecortex_orchestrate::open_assistant_store(&dir)
            .map_err(|e| anyhow::anyhow!("open assistants store: {e}"))?,
    );
    let depth = flags
        .delegation_depth
        .unwrap_or_else(primecortex_cli::web::delegation_depth_from_env);
    let state = Arc::new(
        primecortex_cli::web::WebState::new(
            store,
            runner,
            provider.slug().to_owned(),
            provider.default_model().to_owned(),
            token.clone(),
            workdir.clone(),
        )
        .with_delegation_runtime(Arc::clone(&provider), tools, web_cfg)
        .with_assistants(assistants)
        .with_delegation_depth(depth)
        .with_remote_hub(remote_hub),
    );
    let port = flags.port.unwrap_or(8765);
    let host = flags.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned());
    let addr: std::net::SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| anyhow::anyhow!("bad --host/--port {host}:{port}: {e}"))?;
    if !addr.ip().is_loopback() {
        eprintln!(
            "WARNING: primecortex web binds {addr} (NOT loopback). Anyone who can reach it can use the agent \
             (gated tools via the approval flow). Set PRIMECORTEX_WEB_TOKEN and/or put a TLS reverse proxy in front — \
             this binary serves plain HTTP only."
        );
    }
    if token.is_none() {
        eprintln!(
            "WARNING: PRIMECORTEX_WEB_TOKEN is not set — the web API is open to anyone who can reach {addr} \
             (loopback containment only). Set the token env var to gate /api and /v1 with a Bearer token."
        );
    } else {
        eprintln!("primecortex web: token gate on (PRIMECORTEX_WEB_TOKEN set)");
    }
    eprintln!(
        "primecortex web serving http://{addr}/ (provider={}, model={}, data-dir={}) — Ctrl-C to stop",
        provider.slug(),
        provider.default_model(),
        dir.display()
    );
    primecortex_cli::web::serve(state, addr)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// `primecortex handoff send -m TEXT [--session ID] [--data-dir DIR]`
/// / `list` / `get <id>` / `daemon` (local detached continuation).
///
/// Honest scope: this is a **local** handoff to a detached daemon
/// process on this machine — there is no cloud backend. `send`
/// queues the record and spawns the daemon detached (own session);
/// the daemon continues queued records and writes heartbeats +
/// results back to the data-dir files that `list`/`get` read.
async fn cmd_handoff(args: &[String]) -> anyhow::Result<()> {
    use primecortex_orchestrate::{DaemonStatus, HandoffStore};
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `-m`/`--message` and `--session` are parsed by hand here (the
    // shared flag parser has no short flags).
    let mut message: Option<String> = None;
    let mut session_id: Option<String> = None;
    let id_arg: Option<String> = None;
    let mut tail: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-m" | "--message" => {
                i += 1;
                message = rest.get(i).cloned();
            }
            "--session" => {
                i += 1;
                session_id = rest.get(i).cloned();
            }
            other => {
                if let Some(v) = other.strip_prefix("--message=") {
                    message = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--session=") {
                    session_id = Some(v.to_owned());
                } else if other.starts_with('-') {
                    tail.push(other.to_owned());
                } else if id_arg.is_none() {
                    // positional after subcommand: for `get` it is the
                    // handoff id; keep it in tail for flag parsing.
                    tail.push(other.to_owned());
                } else {
                    tail.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    let flags = parse_flags(&tail)?;
    let dir = data_dir(&flags);
    ensure_dir(&dir)?;
    let store = HandoffStore::open(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;

    match sub {
        "send" => {
            let text = message
                .clone()
                .or_else(|| {
                    if flags.positional.is_empty() {
                        None
                    } else {
                        Some(flags.positional.join(" "))
                    }
                })
                .unwrap_or_default();
            if text.trim().is_empty() {
                eprintln!(
                    "usage: primecortex handoff send -m \"<text>\" [--session ID] [--data-dir DIR]"
                );
                std::process::exit(2);
            }
            let record = store
                .queue(session_id, text)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let daemon_pid = primecortex_orchestrate::spawn_daemon_detached(&dir);
            println!(
                "handoff queued: {} (local daemon pid: {})",
                record.id,
                daemon_pid.map_or_else(|| "none spawned".to_owned(), |p| p.to_string())
            );
            println!(
                "note: local handoff only — no cloud backend; the detached daemon on this machine continues it."
            );
            Ok(())
        }
        "list" => {
            let records = store.list();
            let daemon = store.daemon_status();
            match &daemon {
                Some(d) => println!(
                    "local handoff daemon: pid {} state {} updated {} handled {}",
                    d.pid, d.state, d.updated_at, d.handled
                ),
                None => println!("local handoff daemon: none recorded (no daemon heartbeat yet)"),
            }
            if records.is_empty() {
                println!("no handoffs yet (data: {})", dir.display());
                return Ok(());
            }
            for r in &records {
                println!(
                    "{}  [{}]  session={}  {}",
                    r.id,
                    r.status,
                    r.session_id.as_deref().unwrap_or("-"),
                    r.message.chars().take(80).collect::<String>()
                );
            }
            Ok(())
        }
        "get" => {
            let id = flags
                .positional
                .first()
                .cloned()
                .or_else(|| id_arg.clone())
                .ok_or_else(|| anyhow::anyhow!("usage: primecortex handoff get <id>"))?;
            match store.get(&id) {
                Some(r) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&r.to_json()).unwrap_or_default()
                    );
                    Ok(())
                }
                None => {
                    eprintln!("handoff {id} not found");
                    std::process::exit(1);
                }
            }
        }
        "daemon" => {
            // Detached continuation loop: poll for queued records,
            // continue each as one agent turn (fake/live per env,
            // deny-by-default approvals), record result, heartbeat.
            let workdir = cwd(&flags);
            let provider =
                pick_provider_for_role(flags.model.as_deref(), flags.fake, flags_role(&flags));
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            let cfg = with_self_refine(agent_config(flags.reasoning.as_deref()), flags.self_refine);
            let pid = std::process::id();
            let mut handled = 0usize;
            eprintln!(
                "primecortex handoff daemon: pid {pid} watching {} (local only, no cloud)",
                dir.display()
            );
            loop {
                let heartbeat = DaemonStatus {
                    pid,
                    state: "running".to_owned(),
                    updated_at: chrono::Utc::now().timestamp(),
                    handled,
                };
                let _ = store.write_heartbeat(&heartbeat);
                match store.next_queued() {
                    Some(record) => {
                        let _ = store.update(&record.id, "running", Some(pid), None, None);
                        let session = record
                            .session_id
                            .clone()
                            .and_then(|s| s.parse::<SessionId>().ok())
                            .map(|id| Session {
                                id,
                                title: None,
                                state: primecortex_types::SessionState::Running,
                                provider: provider.slug().to_owned(),
                                model: provider.default_model().to_owned(),
                                cwd: workdir.clone(),
                                created_at: chrono::Utc::now().timestamp(),
                                updated_at: chrono::Utc::now().timestamp(),
                            })
                            .unwrap_or_else(|| {
                                Session::new_draft(
                                    provider.slug(),
                                    provider.default_model(),
                                    &workdir,
                                )
                            });
                        let agent =
                            Agent::new(Arc::clone(&provider), Arc::clone(&tools), cfg.clone());
                        let ctx = ToolContext {
                            cwd: workdir.clone(),
                            session_id: session.id.to_string(),
                        };
                        let mut history: Vec<Message> = Vec::new();
                        match agent
                            .run_turn(&mut history, record.message.clone(), &ctx)
                            .await
                        {
                            Ok(out) => {
                                let _ = store.update(
                                    &record.id,
                                    "done",
                                    Some(pid),
                                    Some(out.text),
                                    None,
                                );
                            }
                            Err(e) => {
                                let _ = store.update(
                                    &record.id,
                                    "failed",
                                    Some(pid),
                                    None,
                                    Some(e.to_string()),
                                );
                            }
                        }
                        handled += 1;
                    }
                    None => {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        }
        other => {
            eprintln!(
                "unknown handoff subcommand: {other}\nusage: primecortex handoff send -m \"<text>\" [--session ID]|list|get <id>|daemon [--data-dir DIR]"
            );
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

const USAGE: &str = "usage: primecortex <command> [options]\n\
  run \"<prompt>\" [--cwd DIR] [--model M] [--reasoning E] [--role R] [--config FILE] [--max-context-tokens N] [--keep-recent N] [--approve-all|--deny-gated] [--data-dir DIR]\n\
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
        "voice" => cmd_voice(args).await?,
        "web" => cmd_web(args).await?,
        "handoff" => cmd_handoff(args).await?,
        "mcp" => cmd_mcp(args).await?,
        "memory" => cmd_memory_async(args).await?,
        "skills" => cmd_skills(args)?,
        "schedule" => cmd_schedule(args).await?,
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
