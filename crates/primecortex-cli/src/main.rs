//! `primecortex` binary: persistent daily-use CLI.
//!
//! Commands: `run`, `repl`/`chat`, `tui`, `sessions …`, `models`, `doctor`,
//! `voice status`, `memory …`, `skills …`, `schedule …`, plus the existing
//! `eval`/`bench`/`serve`/`acp`.
//!
//! Configuration via env (never flags, never logged):
//!   PRIMECORTEX_BASE_URL (default https://openrouter.ai/api/v1)
//!   PRIMECORTEX_API_KEY  (required for live mode)
//!   PRIMECORTEX_MODEL    (default anthropic/claude-sonnet-4)
//!   PRIMECORTEX_SIDE_MODEL (optional cheap model id for side-calls — reflection/profile/compaction; empty/unset = Reviewer/Compactor role routing unchanged)
//!   PRIMECORTEX_PROVIDER (default openrouter; override slug when using a custom endpoint)
//!   PRIMECORTEX_REASONING (default max)
//!   PRIMECORTEX_DATA_DIR (session/memory/skills/schedule storage root)
//!   PRIMECORTEX_TELEGRAM_BOT_TOKEN / _ALLOWED_CHAT_IDS / _API_BASE (`telegram` gateway only)
//!   PRIMECORTEX_TRIFECTA (off|confirm|block; lethal-trifecta egress policy, default confirm)
//!   PRIMECORTEX_VERIFY_FILTER=1 (opt-in fast verify: `verify:`-marked cargo test runs via shell.run become filtered --lib runs; see shell.run tool description)
//!   PRIMECORTEX_SHARED_CARGO_TARGET (opt-in: sets CARGO_TARGET_DIR for shell.run children to this path)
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
use primecortex_orchestrate::{ChildTask, Heartbeat, WaveConfig, run_wave_with};
use primecortex_provider::Provider;
use primecortex_provider::catalog::{PROVIDER_CATALOG, ProvidersConfig, find_provider, mask_key};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    HarnessProfile, LoadedMcp, Tool, ToolContext, ToolRegistry, VoiceSpeakTool, builtin_registry,
    load_mcp_into, mcp_config_path, profiled_registry, voice_status,
};
use primecortex_types::{
    ContentPart, MemoryEntry, MemoryKind, Message, PrimeCortexError, Role, Session, SessionId,
    SkillStatus,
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
            .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned()),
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

/// Default routing file name inside the data dir.
const ROUTING_FILE_NAME: &str = "routing.toml";

/// Where the routing config for this invocation comes from (for
/// doctor/error messages).
fn routing_source(flags: &Flags) -> Option<PathBuf> {
    flags
        .config
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from))
        .or_else(|| {
            let dir = data_dir(flags);
            let candidate = dir.join(ROUTING_FILE_NAME);
            candidate.is_file().then_some(candidate)
        })
}

/// Load the routing config for this invocation (`--config` >
/// `$PRIMECORTEX_CONFIG` > `<data-dir>/routing.toml` when present).
///
/// - No file anywhere → `Ok(None)` (env-only path, legacy behaviour).
/// - A named file that is missing/unreadable/unparseable, or whose
///   role resolution fails (unknown provider/wire) → loud `Err`
///   naming the file. Never a silent fake.
fn load_routing_config(flags: &Flags) -> anyhow::Result<Option<RoutingConfig>> {
    let named_explicit = flags.config.is_some() || env_nonempty("PRIMECORTEX_CONFIG").is_some();
    let Some(path) = routing_source(flags) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path).map_err(|e| {
        anyhow::anyhow!(
            "routing config {} could not be read: {e} (fix the path or remove --config/$PRIMECORTEX_CONFIG)",
            path.display()
        )
    })?;
    let mut cfg = RoutingConfig::from_toml(&text).map_err(|e| {
        anyhow::anyhow!(
            "routing config {} is invalid: {e} (check wires: chat_completions|responses|messages|bedrock|fake; providers/roles must match)",
            path.display()
        )
    })?;
    // Validate every role eagerly: an unknown provider/wire must fail
    // loudly here, not silently at first use. (Wire parsing is
    // serde-enum based: an unknown wire name already failed above.)
    for role in ModelRole::all() {
        cfg.resolve(role).map_err(|e| {
            anyhow::anyhow!(
                "routing config {} does not resolve role {}: {e}",
                path.display(),
                role.as_str()
            )
        })?;
    }
    let _ = named_explicit;
    apply_env_overrides(&mut cfg);
    // --model override layers onto the worker provider route model.
    if let Some(model) = &flags.model
        && let Ok(worker) = cfg.resolve(ModelRole::Worker)
        && let Some(route) = cfg.providers.get_mut(&worker.slug)
    {
        route.model = model.clone();
    }
    Ok(Some(cfg))
}

/// Provider for one role — the single path all surfaces share
/// (run/repl/tui/acp/eval/schedule/wave/models).
///
/// Order: `--fake` forces the deterministic fake (byte-identical
/// offline behaviour) *unless* a routing config was explicitly named
/// (`--config`/`$PRIMECORTEX_CONFIG`/data-dir file), in which case
/// the config decides (a `fake` wire stays fake; any other wire is
/// built by the registry and fails loudly when unresolvable).
/// Without any config: env-live (`PRIMECORTEX_API_KEY`) or fake.
/// A broken named config is an `Err`, never a silent fallback.
fn pick_provider_for_role(flags: &Flags, role: ModelRole) -> anyhow::Result<Arc<dyn Provider>> {
    let routing = load_routing_config(flags)?;
    if flags.fake && routing.is_none() {
        return Ok(Arc::new(FakeProvider::text_only("ready")));
    }
    if let Some(cfg) = routing {
        let registry = ProviderRegistry::new(cfg);
        return registry.provider_for(role).map_err(|e| {
            anyhow::anyhow!(
                "routing config could not build provider for role {}: {e}",
                role.as_str()
            )
        });
    }
    if !flags.fake
        && let Some(cfg) = live_config(flags.model.as_deref())
    {
        return Ok(live_provider(&cfg));
    }
    if !flags.fake {
        let dir = data_dir(flags);
        if let Ok(pcfg) = ProvidersConfig::load(&dir)
            && let Some(r) = pcfg.resolve_active_any(flags.model.as_deref())
        {
            return Ok(primecortex_provider::catalog::build_provider_for_wire(
                &r.id,
                r.wire,
                r.api_key,
                r.base_url,
                r.model,
                r.region.as_deref(),
            ));
        }
    }
    Ok(Arc::new(FakeProvider::text_only("ready")))
}

fn provider_key_status_for(flags: &Flags) -> String {
    if flags.fake {
        return "offline".to_owned();
    }
    if env_nonempty("PRIMECORTEX_API_KEY").is_some() {
        return "env".to_owned();
    }
    let dir = data_dir(flags);
    if let Ok(pcfg) = ProvidersConfig::load(&dir)
        && let Some(r) = pcfg.resolve_active_any(flags.model.as_deref())
    {
        if r.is_custom {
            return if r.api_key.is_empty() {
                "custom".to_owned()
            } else {
                "saved".to_owned()
            };
        }
        if let Some(spec) = find_provider(&r.id) {
            return pcfg.status_label(spec).to_owned();
        }
    }
    "offline".to_owned()
}

/// Reviewer provider for reflection/distillation (honest fallback:
/// routing reviewer role → env-live → fake template provider).
///Never errors: reflection is learning, not control flow — a broken
/// routing config still surfaces a template reflection, labelled.
fn pick_provider_for_review(flags: &Flags) -> Arc<dyn Provider> {
    match pick_provider_for_role(flags, ModelRole::Reviewer) {
        Ok(provider) => provider,
        Err(_) => Arc::new(FakeProvider::text_only(
            "review the turn; repeat what worked.",
        )),
    }
}

/// Env-only variant kept for the TUI factory (no Flags in scope):
/// resolves through `PRIMECORTEX_CONFIG` only, loudly on error via
/// the returned Err (callers fall back to the factory provider only
/// for the *interactive* /model rebuild, never at startup).
fn routing_config_from_env() -> anyhow::Result<Option<RoutingConfig>> {
    let Some(path) = env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("routing config {} could not be read: {e}", path.display()))?;
    let mut cfg = RoutingConfig::from_toml(&text)
        .map_err(|e| anyhow::anyhow!("routing config {} is invalid: {e}", path.display()))?;
    apply_env_overrides(&mut cfg);
    Ok(Some(cfg))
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
    let cfg = match load_routing_config(flags) {
        Ok(Some(cfg)) => cfg,
        Ok(None) if flags.fake => RoutingConfig::fake(),
        Ok(None) => RoutingConfig::default(),
        Err(e) => {
            eprintln!("primecortex: routing config error (compaction disabled): {e}");
            return None;
        }
    };
    Some(Arc::new(primecortex_core::Compactor::new(
        Arc::new(ProviderRegistry::new(cfg)),
        primecortex_core::CompactionConfig::with_budget(budget, keep_recent),
    )))
}

/// Side-call provider (Masterplan 2.3): built only when
/// `PRIMECORTEX_SIDE_MODEL` is non-empty; empty/unset = `None` =
/// previous behaviour (Reviewer role for reflection/profile,
/// Compactor-role chain for compaction). This is a fixed routing
/// rule, not a learned router, and it introduces no new provider
/// wire — the model id is layered onto the existing resolution
/// paths:
/// - routing config present → the Reviewer route (existing wire,
///   base URL and key env) with its model overridden to the side id;
/// - else env-live → the live provider with the side model;
/// - fake/offline (no key or `--fake`) → the same deterministic
///   fake wire the reviewer pick falls back to (a model id has no
///   live meaning offline).
///
/// Never errors (like [`pick_provider_for_review`]): side-calls are
/// learning, not control flow, so a broken routing config degrades
/// to the live/fake fallback instead of failing the invocation.
fn pick_side_provider(flags: &Flags) -> Option<Arc<dyn Provider>> {
    let side_model = env_nonempty("PRIMECORTEX_SIDE_MODEL")?;
    if let Ok(Some(mut cfg)) = load_routing_config(flags) {
        let provider_slug = cfg
            .roles
            .get("reviewer")
            .map(|r| r.provider.clone())
            .or_else(|| cfg.roles.get("worker").map(|r| r.provider.clone()))
            .unwrap_or_else(|| "openai-compatible".to_owned());
        cfg.roles
            .entry("reviewer".to_owned())
            .or_insert_with(|| RoleRoute {
                provider: provider_slug,
                model: String::new(),
                fallbacks: Vec::new(),
                reasoning_effort: None,
            })
            .model = side_model.clone();
        if let Ok(provider) = ProviderRegistry::new(cfg).provider_for(ModelRole::Reviewer) {
            return Some(provider);
        }
    }
    if !flags.fake
        && let Some(cfg) = live_config(Some(&side_model))
    {
        return Some(live_provider(&cfg));
    }
    Some(Arc::new(FakeProvider::text_only("ready")))
}

/// Attach the learning layer (Reflexion buffer + ACE playbook +
/// MemGPT paging) to an [`AgentConfig`] for one invocation.
///
/// - **Opt-out**: `PRIMECORTEX_LEARNING=0` (or `false`/`off`) disables
///   everything; default ON. Existing tests stay green because the
///   defaults only *add* context (newest 3 reflections, playbook
///   section when entries exist) and a paging budget only when
///   `--page-budget` / `$PRIMECORTEX_PAGE_BUDGET` is set (> 0).
/// - **Reflections**: the invocation's session store (shared with
///   persistence) becomes the episodic reflection buffer; the
///   reflector provider is the Reviewer role through the SAME
///   routing path (`pick_provider_for_role`) — fake mode uses the
///   fake wire, never a live model.
/// - **Side-call routing (2.3)**: when `PRIMECORTEX_SIDE_MODEL` is
///   set/non-empty, [`pick_side_provider`] builds the cheap side
///   provider here and it is attached as `side_provider` — the
///   Reflector, the ProfileExtractor and (via the agent's effective
///   compactor) compaction summarization then use it instead of the
///   Reviewer/Compactor routes. Empty/unset leaves `side_provider`
///   `None` (previous behaviour, byte-identical). Fixed rule, no
///   learned router, no new wire.
/// - **Playbook**: loaded once from the memory store
///   (`load_playbook`); empty → no section (bit-stable for users
///   without playbook entries).
/// - **Profile facts**: the SAME memory store (opened once here) is
///   attached as `profile_store`; post-turn extraction of explicitly
///   stated user/infra facts+preferences runs through the Reviewer
///   provider (`crate::profile`). Open failure leaves it `None`
///   (extraction off, turn paths unchanged).
/// - **Skills (Voyager injection)**: the skill registry is loaded
///   from the same data dir the `skills` commands read
///   (`<data>/skills`, via [`load_skills`]) and attached as
///   `skill_registry`; at turn start the agent injects the top-3
///   matching active skills (progressive disclosure, capped —
///   see `primecortex_core::agent`). Loaded once per invocation;
///   attached only when non-empty (empty → no injection,
///   bit-stable). A broken SKILL.md is skipped with a stderr
///   warning (counted) — valid skills still inject (`skills list`
///   reports the same warnings). Attach never fails the turn path.
///   Opt-out above leaves it `None`.
/// - **Paging**: `--page-budget N` / `$PRIMECORTEX_PAGE_BUDGET`
///   (estimated tokens). Composes BEFORE compaction folding and is
///   reversible (`memory.page_in`); compaction signatures unchanged.
/// - **Production holdout (Opus Runde 6 Q4)**: `build_agent` runs
///   the per-session assignment (`apply_holdout_assignment`) after
///   this attach, with the session id known; split knobs come from
///   `PRIMECORTEX_HOLDOUT_PCT` (digits, 0..=100, default 50) and
///   `PRIMECORTEX_HOLDOUT_SALT` (default `primecortex-holdout-v1`,
///   fixed in code). Env tunes the SPLIT only — the arm itself is
///   the deterministic per-(session, project) hash draw persisted
///   in `sessions.holdout_arm`, never a per-process env flip
///   (clusters sessions, Opus Q4). An explicit
///   `PRIMECORTEX_LESSON_STORE=off|readonly|holdout` always wins
///   over the draw.
fn attach_learning(
    cfg: &mut primecortex_core::AgentConfig,
    flags: &Flags,
    sessions: &Arc<primecortex_core::SessionStore>,
    data: &Path,
    reviewer: Arc<dyn Provider>,
) {
    // Lesson store mode + frozen costly p50 (Opus Runde 3): parsed
    // BEFORE the learning opt-out so an explicit arm still lands in
    // the config (and its hash) when learning is off — with no
    // store attached the mode simply has nothing to gate. Unknown
    // values keep the defaults (ReadWrite / no override), never a
    // guessed arm flip.
    if let Some(mode) =
        lesson_store_mode_from_value(env_nonempty("PRIMECORTEX_LESSON_STORE").as_deref())
    {
        cfg.lesson_store_mode = mode;
    }
    if let Some(p50) =
        costly_p50_override_from_value(env_nonempty("PRIMECORTEX_COSTLY_P50").as_deref())
    {
        cfg.costly_success_p50_override = Some(p50);
    }
    if learning_disabled() {
        return;
    }
    cfg.reflections = Some(Arc::clone(sessions));
    cfg.reflector_provider = Some(reviewer);
    // Side-call routing (2.3): cheap side provider only when
    // `PRIMECORTEX_SIDE_MODEL` is set; `None` = previous behaviour.
    cfg.side_provider = pick_side_provider(flags);
    // Real CLI paths never make the user wait for the Reviewer:
    // reflection/profile/ExpeL run in a spawned task.
    cfg.reflect_async = true;
    // Harness prompt notes join the per-turn dynamic context.
    if let Ok(harness) = primecortex_core::HarnessState::open(data)
        && let Ok(slugs) = harness.list_prompt_notes()
    {
        let mut notes = String::from("\n\n## Harness prompt notes\n");
        let mut any = false;
        for slug in &slugs {
            if let Ok(Some(text)) = harness.read_prompt_note(slug) {
                notes.push_str(&format!("- {slug}: {}\n", text.trim()));
                any = true;
            }
        }
        if any {
            cfg.harness_notes = Some(notes);
        }
    }
    // One memory-store open serves both the playbook snapshot and
    // post-turn profile extraction (no second open). `Mutex` because
    // the rusqlite store is not `Sync` and the Agent is shared
    // across tasks (see `AgentConfig::profile_store`).
    if let Ok(memory) = open_memory_store(data) {
        let memory = Arc::new(std::sync::Mutex::new(memory));
        cfg.profile_store = Some(Arc::clone(&memory));
        if let Ok(guard) = memory.lock()
            && let Ok(entries) = primecortex_memory::load_playbook(&guard)
            && !entries.is_empty()
        {
            cfg.playbook = Some(entries);
        }
    }
    // Skills registry (same unified store as the `skills` commands
    // and the harness K component: `<data>/skills`). Broken files
    // are skipped with warnings (see `load_skills`) — one bad
    // SKILL.md never disables injection for the valid skills.
    if let Ok(registry) = load_skills(data)
        && !registry.is_empty()
    {
        cfg.skill_registry = Some(Arc::new(std::sync::Mutex::new(registry)));
    }
    let paging_budget = flags.page_budget.filter(|b| *b > 0).or_else(|| {
        env_nonempty("PRIMECORTEX_PAGE_BUDGET")
            .and_then(|v| v.parse::<usize>().ok().filter(|b| *b > 0))
    });
    cfg.paging_budget = paging_budget;
}

/// Lesson-store mode from a `PRIMECORTEX_LESSON_STORE` value
/// (`off|readonly|readwrite|holdout`, see
/// [`primecortex_memory::lessons::LessonStoreMode::from_env_value`]):
/// `None` (unset/unknown) keeps the `ReadWrite` default.
fn lesson_store_mode_from_value(
    value: Option<&str>,
) -> Option<primecortex_memory::lessons::LessonStoreMode> {
    primecortex_memory::lessons::LessonStoreMode::from_env_value(value)
}

/// Frozen costly-success p50 from a `PRIMECORTEX_COSTLY_P50` value:
/// digits only (trimmed), parsed as `usize`, `0` rejected (a frozen
/// baseline must be a positive step median; `Some(0)` remains
/// available programmatically in `AgentConfig`). Anything else —
/// unset, empty, signed, fractional, junk — is `None` (no override,
/// historical p50 as before).
fn costly_p50_override_from_value(value: Option<&str>) -> Option<usize> {
    let raw = value?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok().filter(|n| *n > 0)
}

/// Whether the learning layer is opted out for this invocation
/// (`PRIMECORTEX_LEARNING=0|false|off`, case-insensitive).
fn learning_disabled() -> bool {
    matches!(
        env_nonempty("PRIMECORTEX_LEARNING")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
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
    // Auth state for ACP `auth/status` (boolean only — never the key):
    // mirrors the credential branches of `pick_provider_for_role`
    // (routing config, else the env-key live provider unless `--fake`).
    let authenticated = load_routing_config(flags).ok().flatten().is_some()
        || (!flags.fake && live_config(flags.model.as_deref()).is_some());
    // Context-window size for ACP `usage_update` (same precedence as
    // the compactor budget: flag, else env). Without this the
    // server's size stays 0 on the binary path and `usage_update`
    // is never sent; with it, the notification carries real numbers.
    let context_window_tokens = flags
        .max_context_tokens
        .or_else(|| env_nonempty("PRIMECORTEX_MAX_CONTEXT_TOKENS").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    let server = match build_compactor(flags) {
        Some(compactor) => AcpServer::new_with_compactor(provider, tools, cfg, cwd, compactor),
        None => AcpServer::new(provider, tools, cfg, cwd),
    };
    server
        .with_authenticated(authenticated)
        .with_context_window_tokens(context_window_tokens)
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
    registry_with_mcp_for(data, HarnessProfile::Rich).await
}

/// Like [`registry_with_mcp`], then filtered through
/// [`profiled_registry`]: under `minimal`/`bash-only` MCP tools are
/// dropped too (none of their names are on the profile allowlists) —
/// the profile is the whole offered toolset, not built-ins only.
/// `Rich` is the identity (historical behaviour).
fn vault_prompt_addendum(data: &Path) -> String {
    let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| data.join("vault"));
    if let Ok(vdb) = primecortex_vault::RustVaultDb::open(&vault_dir) {
        let digest = vdb.prompt_digest(12, 2400);
        if !digest.is_empty() {
            return digest;
        }
    }
    String::new()
}

async fn registry_with_mcp_for(
    data: &Path,
    profile: HarnessProfile,
) -> anyhow::Result<(Arc<ToolRegistry>, LoadedMcp)> {
    let mut reg = builtin_registry();
    let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| data.join("vault"));
    let instance_id =
        std::env::var("PRIMECORTEX_INSTANCE_ID").unwrap_or_else(|_| "primecortex".to_owned());
    if let Ok(vault) = primecortex_vault::SharedVault::open(vault_dir, instance_id) {
        vault.register_tools(&mut reg);
    }
    primecortex_a2a::register_a2a_tools(&mut reg);
    let mem_store = open_memory_store(data)
        .ok()
        .map(|m| Arc::new(std::sync::Mutex::new(m)));
    let sess_store = open_session_store(data).ok();
    let skill_reg = load_skills(data)
        .ok()
        .map(|s| Arc::new(std::sync::Mutex::new(s)));
    primecortex_core::register_core_agent_tools(
        &mut reg,
        &primecortex_core::CoreToolDeps {
            memory_store: mem_store,
            session_store: sess_store,
            skill_registry: skill_reg,
            skills_dir: Some(skills_dir(data)),
        },
    );
    if let Ok(job_reg) = open_job_registry(data) {
        reg.register(Arc::new(primecortex_orchestrate::ScheduleManageTool::new(
            Arc::new(job_reg),
        )));
    }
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
    Ok((Arc::new(profiled_registry(&reg, profile)), loaded))
}

/// Resolve the harness profile from an explicit flag value and an
/// env value (`--profile` wins over `$PRIMECORTEX_PROFILE`; neither
/// set = `smart`, the zero-leak default). An unknown name is an
/// `Err` carrying the supported list — callers decide between a
/// loud exit-2 ([`profile_or_exit2`], validated commands) and a
/// documented fallback (unvalidated helper paths). Pure function.
fn resolve_profile_from(flag: Option<&str>, env: Option<&str>) -> Result<HarnessProfile, String> {
    let raw = flag.or(env);
    match raw {
        None => Ok(HarnessProfile::Smart),
        Some(v) => HarnessProfile::parse(v).ok_or_else(|| {
            format!(
                "unsupported --profile {v:?} (supported: {}; \
                 also via env PRIMECORTEX_PROFILE)",
                HarnessProfile::NAMES.join(", ")
            )
        }),
    }
}

/// [`resolve_profile_from`] for one invocation's flags + env.
fn resolve_profile(flags: &Flags) -> Result<HarnessProfile, String> {
    resolve_profile_from(
        flags.profile.as_deref(),
        env_nonempty("PRIMECORTEX_PROFILE").as_deref(),
    )
}

/// Validated profile resolution for agent-building commands
/// (run/repl/wave/eval): an unknown `--profile`/`$PRIMECORTEX_PROFILE`
/// value prints the unsupported message with the supported list and
/// exits 2 — never a panic, never a silent `rich` fallback.
fn profile_or_exit2(flags: &Flags) -> HarnessProfile {
    match resolve_profile(flags) {
        Ok(profile) => profile,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    }
}

fn agent_config(reasoning_override: Option<&str>) -> AgentConfig {
    agent_config_for(reasoning_override, None)
}

fn agent_config_for(reasoning_override: Option<&str>, personality: Option<&str>) -> AgentConfig {
    let reasoning = reasoning_override
        .map(str::to_owned)
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| "max".to_owned());
    let personality = personality
        .map(str::to_owned)
        .or_else(|| env_nonempty("PRIMECORTEX_PERSONALITY"))
        .unwrap_or_else(|| "default".to_owned());
    // Self-Refine rounds: PRIMECORTEX_SELF_REFINE env (flag overrides
    // are layered by callers via with_self_refine).
    let self_refine_rounds = env_nonempty("PRIMECORTEX_SELF_REFINE")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(primecortex_core::MAX_SELF_REFINE_ROUNDS);
    AgentConfig {
        reasoning_effort: reasoning,
        personality,
        self_refine_rounds,
        // Env profile as the global default for helper paths that
        // build configs without Flags (TUI factory, ACP). Unknown
        // env values fall back to rich HERE; the validated commands
        // (run/repl/wave/eval) exit 2 via profile_or_exit2 first.
        profile: resolve_profile_from(None, env_nonempty("PRIMECORTEX_PROFILE").as_deref())
            .unwrap_or_default(),
        ..AgentConfig::default()
    }
}

fn flags_agent_config(flags: &Flags) -> AgentConfig {
    let mut cfg = with_self_refine(
        agent_config_for(flags.reasoning.as_deref(), flags.personality.as_deref()),
        flags.self_refine,
    );
    // --profile (else env, else rich) is the single flags wiring
    // point: build_agent (run/repl), wave and bench all reach it,
    // and AgentConfig::profile makes Agent::new filter the toolset.
    // Validated commands already exited 2 on an unknown value; the
    // unwrap_or_default here only guards unvalidated helper paths.
    cfg.profile = resolve_profile(flags).unwrap_or_default();
    cfg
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
///
/// WARNING: `--approve-all` is the riskier mode — every gated call runs
/// with no human ever seeing its arguments. It stays an explicit
/// opt-in only; without it, approvals are bound per (tool, args),
/// single-use, with a 120s TTL (see primecortex-core guardrails).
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
    /// `--daemon-heartbeat "id|prompt|seconds"` (daemon start; repeatable).
    /// Separate from `heartbeat` (schedule-run seconds interval) so both
    /// wave-6 surfaces keep working: daemon specs vs ticker wake interval.
    daemon_heartbeats: Vec<String>,
    /// Heartbeat interval for `schedule run` (`--heartbeat SECONDS`).
    heartbeat: Option<u64>,
    /// Wave child count for `primecortex wave "<prompt>" --agents N`.
    agents: Option<usize>,
    /// Personality preset (`--personality NAME` / /personality).
    personality: Option<String>,
    /// MemGPT paging budget in estimated tokens (`--page-budget N`
    /// / `$PRIMECORTEX_PAGE_BUDGET`); `0`/unset = paging off.
    page_budget: Option<usize>,
    /// Session id for `goal` subcommands (`--session ID`).
    session: Option<String>,
    /// Latest-checkpoint rollback for `rollback` (`--latest`).
    latest: bool,
    /// Force flag for `memory reflect --force` (reflect even below
    /// the importance threshold).
    force: bool,
    /// Cross-harness probe for `bench` (`--external`): report foreign
    /// binaries as installed/not-installed (never spawns them here).
    external: bool,
    /// Probe-only `bench` (`--probe-only`): report foreign harnesses
    /// as installed/not-installed and exit 0 — no fake scenarios run.
    probe_only: bool,
    /// `--harness` (wave: force the spawned-wave path with bus display).
    harness: bool,
    /// `--focus TEXT` (refine: narrows the reflector's attention).
    focus: Option<String>,
    /// Raw transcript payload for `skills extract` (`--text`).
    text: Option<String>,
    /// Transcript file path for `skills extract` (`--file`).
    file: Option<String>,
    /// Harness profile (`--profile rich|minimal|bash-only`, else
    /// `$PRIMECORTEX_PROFILE`, else `rich`). Raw string here;
    /// validated by [`profile_or_exit2`] on agent-building commands.
    profile: Option<String>,
    /// Include cwd context files in `skills audit` (`--context`:
    /// AGENTS.md/SOUL.md/CLAUDE.md when present).
    context: bool,
    /// Action audit lookback window in days (`audit --days N`).
    days: Option<i64>,
    /// Export one session as OpenTelemetry OTLP JSON (`audit --otel ID`).
    otel: Option<String>,
    /// Custom endpoint base URL (`providers connect --base-url URL`).
    base_url: Option<String>,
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
            "--heartbeat" => {
                i += 1;
                flags.heartbeat = args.get(i).and_then(|v| v.parse().ok());
            }
            "--agents" => {
                i += 1;
                flags.agents = args.get(i).and_then(|v| v.parse().ok());
            }
            "--page-budget" => {
                i += 1;
                flags.page_budget = args.get(i).and_then(|v| v.parse().ok());
            }
            "--personality" => {
                i += 1;
                flags.personality = args.get(i).cloned();
            }
            "--profile" => {
                i += 1;
                flags.profile = args.get(i).cloned();
            }
            "--session" => {
                i += 1;
                flags.session = args.get(i).cloned();
            }
            "--latest" => flags.latest = true,
            "--force" => flags.force = true,
            "--external" => flags.external = true,
            "--probe-only" => flags.probe_only = true,
            "--approve-all" => flags.approve_all = true,
            "--deny-gated" => flags.deny_gated = true,
            "--vector" => flags.vector = true,
            "--fake" => flags.fake = true,
            "--online" => flags.online = true,
            "--save" => flags.save = true,
            "--autonomous" => flags.autonomous = true,
            "--harness" => flags.harness = true,
            "--context" => flags.context = true,
            "--days" => {
                i += 1;
                flags.days = args.get(i).and_then(|v| v.parse().ok());
            }
            "--otel" => {
                i += 1;
                flags.otel = args.get(i).cloned();
            }
            "--base-url" => {
                i += 1;
                flags.base_url = args.get(i).cloned();
            }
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
            "--text" => {
                i += 1;
                flags.text = args.get(i).cloned();
            }
            "--file" => {
                i += 1;
                flags.file = args.get(i).cloned();
            }
            "--daemon-heartbeat" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    flags.daemon_heartbeats.push(v.clone());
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
                } else if let Some(v) = other.strip_prefix("--text=") {
                    flags.text = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--file=") {
                    flags.file = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--daemon-heartbeat=") {
                    flags.daemon_heartbeats.push(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--heartbeat=") {
                    flags.heartbeat = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--agents=") {
                    flags.agents = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--page-budget=") {
                    flags.page_budget = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--personality=") {
                    flags.personality = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--days=") {
                    flags.days = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--otel=") {
                    flags.otel = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--profile=") {
                    flags.profile = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--session=") {
                    flags.session = Some(v.to_owned());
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
    let data = data_dir(flags);
    let reviewer = pick_provider_for_review(flags);
    let mut agent_cfg = flags_agent_config(flags);
    let plugin_addendum = primecortex_orchestrate::PluginStore::active_prompt_addendum(&data);
    let vault_addendum = vault_prompt_addendum(&data);
    for section in [vault_addendum, plugin_addendum] {
        if !section.is_empty() {
            if !agent_cfg.system.is_empty() {
                agent_cfg.system.push_str("\n\n");
            }
            agent_cfg.system.push_str(&section);
        }
    }
    attach_learning(&mut agent_cfg, flags, store, &data, reviewer);
    if agent_cfg.guardrails.rules.is_none()
        && let Ok(rules) = primecortex_core::PolicyRuleSet::load_default(
            Some(&data),
            Some(Path::new(&session.cwd)),
        )
        && !rules.rules.is_empty()
    {
        agent_cfg.guardrails.rules = Some(rules);
    }
    // Production holdout assignment (Opus Runde 6 Q4): the session
    // id is known here, so draw the arm deterministically and
    // persist it for the report. Best effort metadata — a failed
    // write never blocks the turn (the deterministic draw still
    // governs this agent's mode).
    {
        let session_id = session.id.to_string();
        let arm =
            primecortex_core::apply_holdout_assignment(&mut agent_cfg, &session_id, &session.cwd);
        let _ = store.set_holdout_arm(&session_id, arm);
    }
    let tools = if tools.contains("programmatic") {
        let mut cloned = (*tools).clone();
        let bridge = Arc::new(primecortex_orchestrate::OrchestratedRlmBridge::new(
            Arc::clone(&provider),
            Arc::clone(&tools),
            agent_cfg.clone(),
        ));
        let prog: Arc<dyn Tool> =
            Arc::new(primecortex_tools::ProgrammaticTool::with_bridge(bridge));
        let wrapped = if cloned.has_deferred_proxies()
            && let Some(store) = cloned.get("tool_search").and_then(|t| t.deferred_store())
        {
            Arc::new(primecortex_tools::DeferredBuiltinTool::new(prog, store)) as Arc<dyn Tool>
        } else {
            prog
        };
        cloned.register_replacing("programmatic", wrapped);
        Arc::new(cloned)
    } else {
        tools
    };
    let mut agent = Agent::new(provider, tools, agent_cfg)
        .with_subagents()
        .with_sink(sink)
        .with_approver(approver_for(flags.approve_all, flags.deny_gated));
    if let Ok(hooks_cfg) =
        primecortex_core::HooksConfig::load_default(Some(&data), Some(Path::new(&session.cwd)))
        && !hooks_cfg.hooks.is_empty()
    {
        agent = agent.with_hooks(Arc::new(primecortex_core::CompositeHooks::new(vec![
            Arc::new(primecortex_core::RedactingHook),
            Arc::new(primecortex_core::ConfigHooks::new(hooks_cfg)),
        ])));
    }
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
    if out.quiet_stop {
        println!("[quiet_stop: turn ended without text or tool calls — not counted as success]");
    }
    if out.loop_guard_stopped {
        println!("[loop_guard: identical tool call repeated — turn aborted]");
    }
    if !out.tools_run.is_empty() {
        println!("[tools: {}]", out.tools_run.join(", "));
    }
    // Adaptive cache suffix (Masterplan 1.3): shown only when a wire
    // actually reported cache usage (`Usage::cache_rate` is Some);
    // otherwise the usage line stays byte-identical to before.
    let cache_suffix = match out.usage.cache_rate() {
        Some(rate) => format!(" cache={:.0}%", rate * 100.0),
        None => String::new(),
    };
    println!(
        "[usage: prompt={} completion={} total={} steps={}{}]",
        out.usage.prompt_tokens,
        out.usage.completion_tokens,
        out.usage.total(),
        out.steps,
        cache_suffix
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
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    Some(match key.code {
        KeyCode::Char('c' | 'q') if ctrl => TuiKey::CtrlC,
        KeyCode::Char('k') if ctrl => TuiKey::CtrlK,
        KeyCode::Char('t') if ctrl => TuiKey::CtrlT,
        KeyCode::Char('p') if ctrl => TuiKey::CtrlP,
        KeyCode::Char('m') if ctrl => TuiKey::CtrlM,
        KeyCode::Char('g') if ctrl => TuiKey::CtrlG,
        KeyCode::Char('b') if ctrl => TuiKey::CtrlB,
        KeyCode::Char('n') if ctrl => TuiKey::CtrlN,
        KeyCode::Char('e') if ctrl => TuiKey::CtrlE,
        KeyCode::Char('o') if ctrl => TuiKey::CtrlO,
        KeyCode::Char('u') if ctrl => TuiKey::CtrlU,
        KeyCode::Char('w') if ctrl => TuiKey::CtrlW,
        KeyCode::Char(_) if ctrl => TuiKey::Other,
        KeyCode::Char(c) => TuiKey::Char(c),
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) || alt => TuiKey::ShiftEnter,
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
        KeyCode::BackTab => TuiKey::BackTab,
        KeyCode::F(1) => TuiKey::F1,
        KeyCode::F(5) => TuiKey::F5,
        KeyCode::Esc => TuiKey::Esc,
        _ => TuiKey::Other,
    })
}

/// Map a crossterm mouse event to [`MouseKind`] using the exact rendered
/// [`LayoutHitboxes`] from the last frame — works identically on local TTY,
/// SSH, and Windows Terminal at any window size.
fn map_crossterm_mouse(
    mouse: crossterm::event::MouseEvent,
    state: &primecortex_cli::tui::state::TuiState,
    hb: &primecortex_cli::tui::theme::LayoutHitboxes,
) -> Option<primecortex_cli::tui::state::MouseKind> {
    use crossterm::event::{MouseButton, MouseEventKind};
    use primecortex_cli::tui::state::MouseKind;
    use primecortex_cli::tui::theme::rect_contains;
    let (col, row) = (mouse.column, mouse.row);

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if let Some(mrect) = hb.modal_rect
                && rect_contains(mrect, col, row)
            {
                return Some(MouseKind::ModalScrollUp);
            }
            if let Some(srect) = hb.sessions_pane
                && rect_contains(srect, col, row)
            {
                return Some(MouseKind::ScrollSessionsUp);
            }
            Some(MouseKind::ScrollUp)
        }
        MouseEventKind::ScrollDown => {
            if let Some(mrect) = hb.modal_rect
                && rect_contains(mrect, col, row)
            {
                return Some(MouseKind::ModalScrollDown);
            }
            if let Some(srect) = hb.sessions_pane
                && rect_contains(srect, col, row)
            {
                return Some(MouseKind::ScrollSessionsDown);
            }
            Some(MouseKind::ScrollDown)
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // 1. If a modal is open, route modal clicks first.
            if state.active_modal.is_some() || state.palette_open {
                for (r, tab) in &hb.modal_tabs {
                    if rect_contains(*r, col, row) {
                        return Some(MouseKind::ClickHubTab(*tab));
                    }
                }
                for (r, btn) in &hb.modal_buttons {
                    if rect_contains(*r, col, row) {
                        return Some(MouseKind::ClickModalButton(*btn));
                    }
                }
                for (r, field) in &hb.modal_fields {
                    if rect_contains(*r, col, row) {
                        return Some(MouseKind::ClickModalField(*field));
                    }
                }
                for (r, idx) in &hb.modal_rows {
                    if rect_contains(*r, col, row) {
                        return Some(MouseKind::ClickModalRow(*idx));
                    }
                }
                if let Some(mrect) = hb.modal_rect
                    && !rect_contains(mrect, col, row)
                {
                    return Some(MouseKind::ClickOutsideModal);
                }
                return None;
            }

            // 1b. Autocomplete popup rows over the composer.
            for (r, idx) in &hb.autocomplete_rows {
                if rect_contains(*r, col, row) {
                    return Some(MouseKind::ClickAutocomplete(*idx));
                }
            }

            // 2. Top menu bar chips.
            for (r, action) in &hb.top_buttons {
                if rect_contains(*r, col, row) {
                    return Some(MouseKind::ClickTopMenu(*action));
                }
            }

            // 3. Inline approval / delete buttons.
            if let Some(r) = hb.approval_allow_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickApproval(true));
            }
            if let Some(r) = hb.approval_deny_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickApproval(false));
            }
            if let Some(r) = hb.delete_yes_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickDeleteConfirm(true));
            }
            if let Some(r) = hb.delete_no_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickDeleteConfirm(false));
            }

            // 4. Session list buttons & items.
            if let Some(r) = hb.session_new_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickNewSessionBtn);
            }
            if let Some(r) = hb.session_del_btn
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickDeleteSessionBtn);
            }
            for (r, idx) in &hb.session_items {
                if rect_contains(*r, col, row) {
                    return Some(MouseKind::ClickSession(*idx));
                }
            }

            // 5. Context sidebar quick actions.
            for (r, action) in &hb.context_actions {
                if rect_contains(*r, col, row) {
                    return Some(MouseKind::ClickTopMenu(*action));
                }
            }

            // 6. Transcript & composer focus clicks (tool rows first for toggle).
            for (r, line_idx) in &hb.tool_rows {
                if rect_contains(*r, col, row) {
                    return Some(MouseKind::ClickToolRow(*line_idx));
                }
            }
            if let Some(r) = hb.composer_pane
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickComposer);
            }
            if let Some(r) = hb.transcript_pane
                && rect_contains(r, col, row)
            {
                return Some(MouseKind::ClickTranscript);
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
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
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

    let profile = if flags.profile.is_some() || env_nonempty("PRIMECORTEX_PROFILE").is_some() {
        profile_or_exit2(&flags)
    } else {
        HarnessProfile::Smart
    };
    let reasoning = agent_config(flags.reasoning.as_deref()).reasoning_effort;
    // MCP tools are loaded once for the whole TUI session; `_mcp`
    // owns the connections and must outlive every turn.
    let (tools_for_factory, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let tui_rules =
        primecortex_core::PolicyRuleSet::load_default(Some(&dir), Some(Path::new(&cwd)))
            .ok()
            .filter(|r| !r.rules.is_empty());
    let tui_hooks_cfg =
        primecortex_core::HooksConfig::load_default(Some(&dir), Some(Path::new(&cwd)))
            .ok()
            .filter(|h| !h.hooks.is_empty());
    let provider_for_factory = Arc::clone(&provider);
    let store_for_factory = Arc::clone(&store);
    let approve_all_flag = flags.approve_all;
    let deny_gated_flag = flags.deny_gated;
    // Live `/model` + `/reasoning` overrides: the factory reads these
    // per turn so slash commands take effect without a restart. The
    // provider is rebuilt when the model changes (key/base/slug from
    // the original entrypoint config); without a live key the fake
    // provider stays and only the session/header label changes.
    let initial_personality = flags_agent_config(&flags).personality;
    let initial_provider_slug = provider.slug().to_owned();
    let initial_key_status = provider_key_status_for(&flags);
    type LiveOverrides = Arc<std::sync::Mutex<(Option<String>, String, String, String)>>;
    let live_overrides: LiveOverrides = Arc::new(std::sync::Mutex::new((
        None,
        provider.default_model().to_owned(),
        reasoning.clone(),
        initial_personality,
    )));
    let overrides_for_factory = Arc::clone(&live_overrides);
    let reasoning_for_factory = reasoning.clone();
    let fake_requested = flags.fake;
    let dir_for_factory = dir.clone();
    let compactor_for_factory = build_compactor(&flags);
    // Learning layer (one attach per TUI invocation; the factory
    // clones the resolved fields into every session agent).
    let (
        learn_reflections,
        learn_reviewer,
        learn_side,
        learn_playbook,
        learn_paging,
        learn_profile,
        learn_skills,
        learn_lesson_mode,
        learn_holdout_pct,
        learn_holdout_salt,
    ) = {
        let mut probe = AgentConfig::default();
        let dir_probe = data_dir(&flags);
        attach_learning(
            &mut probe,
            &flags,
            &store,
            &dir_probe,
            pick_provider_for_review(&flags),
        );
        (
            probe.reflections,
            probe.reflector_provider,
            probe.side_provider,
            probe.playbook,
            probe.paging_budget,
            probe.profile_store,
            probe.skill_registry,
            probe.lesson_store_mode,
            probe.holdout_pct,
            probe.holdout_salt,
        )
    };
    let store_for_factory_learning = Arc::clone(&store);
    let tools_for_factory_clone = Arc::clone(&tools_for_factory);
    let agent_factory: primecortex_cli::tui::runtime::AgentFactory =
        Arc::new(move |session: Session, tx| {
            let registry: Arc<ToolRegistry> = Arc::clone(&tools_for_factory_clone);
            let (provider_override_now, model_now, reasoning_now, personality_now) =
                overrides_for_factory.lock().map_or_else(
                    |_| {
                        (
                            None,
                            session.model.clone(),
                            reasoning_for_factory.clone(),
                            "default".to_owned(),
                        )
                    },
                    |g| g.clone(),
                );
            let turn_provider: Arc<dyn primecortex_provider::Provider> = if !fake_requested {
                if let Some(ref pid) = provider_override_now
                    && let Ok(pcfg) = ProvidersConfig::load(&dir_for_factory)
                    && let Some(p) = pcfg.build_provider_for(pid, Some(&model_now))
                {
                    p
                } else if model_now != provider_for_factory.default_model() {
                    match routing_config_from_env() {
                        Ok(Some(cfg)) => {
                            let reg = ProviderRegistry::new(cfg);
                            match reg.provider_for(ModelRole::Worker) {
                                Ok(p) => p,
                                Err(_) => Arc::clone(&provider_for_factory),
                            }
                        }
                        _ => match live_config(Some(&model_now)) {
                            Some(cfg) => live_provider(&cfg),
                            None => match ProvidersConfig::load(&dir_for_factory).ok().and_then(
                                |pcfg| {
                                    pcfg.resolve_active_any(Some(&model_now)).map(|r| {
                                        primecortex_provider::catalog::build_provider_for_wire(
                                            &r.id,
                                            r.wire,
                                            r.api_key,
                                            r.base_url,
                                            r.model,
                                            r.region.as_deref(),
                                        )
                                    })
                                },
                            ) {
                                Some(p) => p,
                                None => Arc::clone(&provider_for_factory),
                            },
                        },
                    }
                } else {
                    Arc::clone(&provider_for_factory)
                }
            } else {
                Arc::clone(&provider_for_factory)
            };
            let plugin_addendum =
                primecortex_orchestrate::PluginStore::active_prompt_addendum(&dir_for_factory);
            let vault_addendum = vault_prompt_addendum(&dir_for_factory);
            let combined_system = [vault_addendum, plugin_addendum]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let mut agent_cfg = AgentConfig {
                system: combined_system,
                reasoning_effort: reasoning_now,
                personality: personality_now,
                profile,
                reflections: learn_reflections
                    .clone()
                    .or_else(|| Some(Arc::clone(&store_for_factory_learning))),
                reflector_provider: learn_reviewer.clone(),
                side_provider: learn_side.clone(),
                playbook: learn_playbook.clone(),
                profile_store: learn_profile.clone(),
                skill_registry: learn_skills.clone(),
                paging_budget: learn_paging,
                lesson_store_mode: learn_lesson_mode,
                holdout_pct: learn_holdout_pct,
                holdout_salt: learn_holdout_salt.clone(),
                ..AgentConfig::default()
            };
            if agent_cfg.guardrails.rules.is_none() {
                agent_cfg.guardrails.rules = tui_rules.clone();
            }
            // `..default()` resets the attach-probe's lesson mode —
            // restore it (Opus Runde 6 Q4 holdout fields ride
            // along), then draw this session's holdout arm with the
            // id known here (persisted best-effort for the report).
            let holdout_session_id = session.id.to_string();
            let holdout_arm = primecortex_core::apply_holdout_assignment(
                &mut agent_cfg,
                &holdout_session_id,
                &session.cwd,
            );
            let _ = store_for_factory_learning.set_holdout_arm(&holdout_session_id, holdout_arm);
            // OPT-OUT: learning disabled via env -> Felder leeren.
            if learning_disabled() {
                agent_cfg.reflections = None;
                agent_cfg.reflector_provider = None;
                agent_cfg.side_provider = None;
                agent_cfg.playbook = None;
                agent_cfg.profile_store = None;
                agent_cfg.skill_registry = None;
                agent_cfg.paging_budget = None;
            }
            let mut agent = Agent::new(turn_provider, registry, agent_cfg);
            if let Some(hcfg) = tui_hooks_cfg.clone() {
                agent = agent.with_hooks(Arc::new(primecortex_core::CompositeHooks::new(vec![
                    Arc::new(primecortex_core::RedactingHook),
                    Arc::new(primecortex_core::ConfigHooks::new(hcfg)),
                ])));
            }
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
        cwd.clone(),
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
    runtime.state_mut().cwd = cwd;
    runtime.state_mut().profile = profile.as_str().to_owned();
    runtime.set_provider_labels(initial_provider_slug, initial_key_status);
    runtime.set_labels(tool_names, provider.default_model().to_owned(), reasoning);
    runtime.set_data_dir(dir);
    runtime.refresh_sessions();

    // Terminal setup: raw mode + alternate screen + mouse capture.
    enable_raw_mode().map_err(|e| anyhow::anyhow!("enable raw mode: {e}"))?;
    let mut stdout = std::io::stdout();
    if let Err(e) = execute!(
        stdout,
        EnterAlternateScreen,
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste
    ) {
        let _ = disable_raw_mode();
        return Err(anyhow::anyhow!("enter alternate screen: {e}"));
    }
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal =
        ratatui::Terminal::new(backend).map_err(|e| anyhow::anyhow!("create terminal: {e}"))?;

    let loop_result: anyhow::Result<()> = async {
        let mut events = EventStream::new();
        let mut hitboxes = primecortex_cli::tui::theme::LayoutHitboxes::default();
        let mut dirty = true;
        loop {
            if dirty {
                terminal
                    .draw(|frame| {
                        primecortex_cli::tui::render::draw_with_hitboxes(
                            frame,
                            runtime.state(),
                            &mut hitboxes,
                        );
                    })
                    .map_err(|e| anyhow::anyhow!("draw: {e}"))?;
                dirty = false;
            }
            if runtime.should_quit() {
                break;
            }
            // Event-driven select: 0% idle CPU when idle, smooth 120ms spinner tick only while streaming.
            let is_running = runtime.state().running;
            tokio::select! {
                biased;
                maybe_ev = events.next() => {
                    match maybe_ev {
                        Some(Ok(Event::Key(key))) => {
                            if let Some(mapped) = map_crossterm_key(key) {
                                runtime.handle_key(mapped);
                                dirty = true;
                            }
                        }
                        Some(Ok(Event::Mouse(mouse))) => {
                            if let Some(mapped) = map_crossterm_mouse(mouse, runtime.state(), &hitboxes) {
                                runtime.handle_mouse(mapped);
                                dirty = true;
                            }
                        }
                        Some(Ok(Event::Paste(text))) => {
                            if !text.is_empty() {
                                runtime.handle_key(TuiKey::Paste(text));
                                dirty = true;
                            }
                        }
                        Some(Ok(Event::Resize(_, _))) => {
                            dirty = true;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    }
                }
                got = runtime.recv_worker() => {
                    if got {
                        dirty = true;
                    }
                }
                () = tokio::time::sleep(std::time::Duration::from_millis(120)), if is_running => {
                    dirty = true;
                }
            }
            if let Ok(mut g) = live_overrides.lock() {
                if let Some(p) = runtime.provider_override() {
                    g.0 = Some(p.to_owned());
                }
                if let Some(m) = runtime.model_override() {
                    g.1 = m.to_owned();
                }
                if let Some(r) = runtime.reasoning_override() {
                    g.2 = r.to_owned();
                }
                if let Some(pers) = runtime.personality_override() {
                    g.3 = pers.to_owned();
                }
            }
        }
        Ok(())
    }
    .await;

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture,
        crossterm::event::DisableBracketedPaste
    );
    let _ = terminal.show_cursor();
    loop_result
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn cmd_run(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    // Unknown --profile/$PRIMECORTEX_PROFILE: exit 2 with the list.
    let profile = profile_or_exit2(&flags);
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex run [--cwd DIR] [--model M] [--reasoning E] [--profile rich|minimal|bash-only] [--approve-all|--deny-gated] [--data-dir DIR] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD] \"<prompt>\""
        );
        std::process::exit(2);
    }
    let prompt = flags.positional.join("\n");
    let prompt =
        primecortex_core::expand_at_references(&prompt, &cwd(&flags), Some(&WebFetchUrlFetcher))
            .await;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let cwd = cwd(&flags);
    let session = new_session(&provider, &cwd);
    let agent = build_agent(provider, tools, &flags, &store, &session).with_reflect_async(false);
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
            // Honest exit codes: a loop-guard abort or a quiet stop
            // is not a successful run (repl keeps the session alive;
            // one-shot `run` reports the failure to the caller).
            if out.loop_guard_stopped || out.quiet_stop {
                std::process::exit(1);
            }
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
    let profile = profile_or_exit2(&flags);
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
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
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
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

/// One tool-effect ledger row as a single greppable line (shared by
/// `sessions ledger` and the ledger section of `sessions replay`).
fn print_ledger_entry(entry: &primecortex_core::session_store::LedgerEntry) {
    println!(
        "#{} turn={} {} {} key={} args_hash={} result_hash={} hash={} prev_hash={} at={}",
        entry.seq,
        entry.turn_index,
        entry.tool,
        entry.status,
        entry.effect_key,
        entry.args_hash,
        entry.result_hash.as_deref().unwrap_or("-"),
        entry.hash,
        entry.prev_hash,
        fmt_ts(entry.created_at)
    );
}

fn cmd_sessions(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--max-depth N` is sessions-local (`sessions tree`); the shared
    // flag parser has no such option, so extract it here before
    // delegating the remaining flags to `parse_flags`. Likewise
    // `sessions grep --role <msg-role>`: the shared parser validates
    // `--role` as a *routing* role (planner|worker|…), so the
    // message-role filter is extracted here for the grep subcommand
    // only and never reaches the shared parser.
    let mut max_depth: Option<usize> = None;
    let mut grep_role: Option<String> = None;
    let mut rest_owned: Vec<String> = Vec::with_capacity(rest.len());
    let mut rest_iter = rest.iter().peekable();
    while let Some(arg) = rest_iter.next() {
        if arg == "--max-depth" {
            let value = rest_iter
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions tree [--max-depth N]"))?;
            max_depth = Some(
                value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--max-depth expects a number, got {value:?}"))?,
            );
        } else if let Some(value) = arg.strip_prefix("--max-depth=") {
            max_depth = Some(
                value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--max-depth expects a number, got {value:?}"))?,
            );
        } else if sub == "grep" && arg == "--role" {
            grep_role = Some(
                rest_iter
                    .next()
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "usage: sessions grep \"<query>\" [--role user|assistant|system|tool]"
                        )
                    })?
                    .clone(),
            );
        } else if sub == "grep"
            && let Some(value) = arg.strip_prefix("--role=")
        {
            grep_role = Some(value.to_owned());
        } else {
            rest_owned.push(arg.clone());
        }
    }
    let flags = parse_flags(&rest_owned)?;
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
                eprintln!(
                    "usage: sessions grep \"<query>\" [--limit N] [--role user|assistant|system|tool]"
                );
                std::process::exit(2);
            }
            // `--role` here filters message roles (extracted in the
            // `cmd_sessions` pre-scan; see there for why it must not
            // go through the shared parser's routing-role slot).
            let role_filter: Option<Vec<primecortex_types::Role>> = match grep_role.as_deref() {
                None => None,
                Some(r) => {
                    let role = match r.to_ascii_lowercase().as_str() {
                        "system" => primecortex_types::Role::System,
                        "user" => primecortex_types::Role::User,
                        "assistant" => primecortex_types::Role::Assistant,
                        "tool" => primecortex_types::Role::Tool,
                        other => anyhow::bail!(
                            "unknown --role {other:?} (expected user|assistant|system|tool)"
                        ),
                    };
                    Some(vec![role])
                }
            };
            let limit = flags.limit.unwrap_or(50);
            // FTS5 first (BM25-ranked, `[…]`-highlighted snippets). The
            // substring scan below is only a fallback for when FTS
            // yields nothing (empty FTS table / no FTS hits, e.g.
            // punctuation-only queries) — never the primary path.
            let fts_hits = store
                .search_messages(&query, limit, role_filter.as_deref())
                .unwrap_or_default();
            if !fts_hits.is_empty() {
                for hit in &fts_hits {
                    println!(
                        "{} [{}] {}: {}",
                        hit.session_id,
                        hit.message_id,
                        primecortex_cli::role_label(hit.role),
                        hit.snippet
                    );
                }
                return Ok(());
            }
            let hits = grep_sessions(&store, &query)?;
            let hits: Vec<_> = hits
                .into_iter()
                .filter(|h| {
                    role_filter.as_ref().is_none_or(|roles| {
                        roles
                            .iter()
                            .any(|r| primecortex_cli::role_label(*r) == h.role)
                    })
                })
                .take(limit)
                .collect();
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
        "tree" => {
            let entries = store
                .list_with_parent()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("no sessions yet (data: {})", dir.display());
                return Ok(());
            }
            use std::collections::{HashMap, HashSet};
            let known: HashSet<SessionId> = entries.iter().map(|(s, _)| s.id).collect();
            let mut children: HashMap<SessionId, Vec<usize>> = HashMap::new();
            let mut roots: Vec<usize> = Vec::new();
            for (i, (_, parent)) in entries.iter().enumerate() {
                match parent {
                    // Self-parented rows and dangling parent ids are
                    // treated as roots (honest tree, no fake nesting).
                    Some(p) if known.contains(p) && *p != entries[i].0.id => {
                        children.entry(*p).or_default().push(i);
                    }
                    _ => roots.push(i),
                }
            }
            // Iterative DFS (roots, then children, newest first as
            // listed); `visited` guards against parent cycles.
            let mut visited: HashSet<SessionId> = HashSet::new();
            let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&i| (i, 0)).collect();
            while let Some((idx, depth)) = stack.pop() {
                let (session, _) = &entries[idx];
                if !visited.insert(session.id) {
                    continue;
                }
                println!(
                    "{}{}  {}  {}  {}",
                    "  ".repeat(depth),
                    session.id,
                    session.state.label(),
                    fmt_ts(session.updated_at),
                    session.title.as_deref().unwrap_or("(untitled)"),
                );
                if max_depth.is_some_and(|max| depth >= max) {
                    continue;
                }
                if let Some(kids) = children.get(&session.id) {
                    for &k in kids.iter().rev() {
                        stack.push((k, depth + 1));
                    }
                }
            }
            Ok(())
        }
        "ledger" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions ledger <id> [--limit N]"))?;
            let id = parse_session_id(&id_text)?;
            // Load first so an unknown session is a loud NotFound,
            // not an empty-looking ledger.
            store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let limit = flags.limit.unwrap_or(200);
            let entries = store
                .ledger_entries(id, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("no tool-effect ledger entries for {id}");
                return Ok(());
            }
            for entry in &entries {
                print_ledger_entry(entry);
            }
            Ok(())
        }
        "verify" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions verify <id>"))?;
            let id = parse_session_id(&id_text)?;
            let report = store
                .ledger_verify(id)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match report.broken_seq {
                Some(seq) => println!(
                    "ledger chain BROKEN at seq {seq}: {} entries checked, {} pending",
                    report.checked,
                    report.pending_seqs.len()
                ),
                None => println!(
                    "ledger chain ok: {} entries checked, {} pending",
                    report.checked,
                    report.pending_seqs.len()
                ),
            }
            if !report.pending_seqs.is_empty() {
                let entries = store
                    .ledger_entries(id, 100_000)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                for entry in entries.iter().filter(|e| e.status == "pending") {
                    println!(
                        "pending (crash suspect — effect outcome unknown): seq {} key={} tool={} turn={}",
                        entry.seq, entry.effect_key, entry.tool, entry.turn_index
                    );
                }
            }
            // Scriptable verdict: exit 1 on a broken chain OR any
            // pending (unfinalized) effect; 0 only when fully clean.
            if !report.chain_ok || !report.pending_seqs.is_empty() {
                std::process::exit(1);
            }
            Ok(())
        }
        "replay" => {
            let id_text = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: sessions replay <id> [--limit N]"))?;
            let id = parse_session_id(&id_text)?;
            let (_session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let limit = flags.limit.unwrap_or(1000);
            let entries = store
                .ledger_entries(id, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            // Dry inspection only: replay prints what was recorded,
            // in recorded order — logged tool effects are NEVER
            // re-executed here.
            println!("replay {id} (dry inspection — tool effects are NOT re-executed)");
            println!(
                "== tool-effect ledger ({} entries, seq order) ==",
                entries.len()
            );
            if entries.is_empty() {
                println!("(no ledger entries)");
            }
            for entry in &entries {
                print_ledger_entry(entry);
            }
            println!("== transcript ({} messages, seq order) ==", messages.len());
            for (i, m) in messages.iter().enumerate() {
                println!(
                    "[{i}] {}: {}",
                    primecortex_cli::role_label(m.role),
                    m.plain_text().replace('\n', " ")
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
                "unknown sessions subcommand: {other}\nusage: primecortex sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\" [--limit N] [--role user|assistant|system|tool]|tree [--max-depth N]|ledger <id> [--limit N]|verify <id>|replay <id> [--limit N]"
            );
            std::process::exit(2);
        }
    }
}

async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
    if args.first().map(String::as_str) == Some("sync") {
        let flags = parse_flags(&args[1..])?;
        let dir = data_dir(&flags);
        let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned());
        let cat = primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
            .await
            .map_err(|e| anyhow::anyhow!("models.dev sync failed: {e}"))?;
        println!(
            "synced {} providers ({} models) from {url} -> {}",
            cat.provider_count(),
            cat.model_count(),
            dir.join("models_dev_cache.json").display()
        );
        return Ok(());
    }
    let flags = parse_flags(args)?;
    if flags.fake && load_routing_config(&flags)?.is_none() {
        println!("fake provider: model listing unsupported (deterministic fake has no catalogue)");
        println!("default model: fake-model");
        return Ok(());
    }
    // Same path as run/repl/tui/acp/eval/schedule: routing config when
    // named, else env-live, else honest no-key note. A broken named
    // config fails loudly (Err), never a silent fake listing.
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    if provider.slug() == "fake" && env_nonempty("PRIMECORTEX_API_KEY").is_none() {
        println!("no API key configured (PRIMECORTEX_API_KEY is unset)");
        println!(
            "set PRIMECORTEX_API_KEY (and PRIMECORTEX_BASE_URL if needed), or pass --fake to see the offline fake."
        );
        println!(
            "default model would be: {}",
            env_nonempty("PRIMECORTEX_MODEL")
                .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned())
        );
        return Ok(());
    }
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

async fn cmd_doctor(args: &[String], online: bool) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let base = env_nonempty("PRIMECORTEX_BASE_URL")
        .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned());
    let model = flags
        .model
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
        .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned());
    let slug = env_nonempty("PRIMECORTEX_PROVIDER").unwrap_or_else(|| "openrouter".to_owned());
    let reasoning = flags
        .reasoning
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| "max".to_owned());
    let key_set = env_nonempty("PRIMECORTEX_API_KEY").is_some();
    let role = flags_role(&flags);
    let routing_path = routing_source(&flags);
    let routed = load_routing_config(&flags);

    println!("primecortex doctor (offline config check — no model calls)");
    println!("  base_url:  {base}");
    println!("  provider:  {slug}");
    println!("  model:     {model}");
    println!("  reasoning: {reasoning}");
    println!("  role:      {}", role.as_str());
    match (&routing_path, &routed) {
        (Some(path), Ok(Some(_))) => {
            println!("  config:    {} (parsed)", path.display());
        }
        (Some(path), Ok(None)) => {
            println!("  config:    {} (named but not loaded)", path.display());
        }
        (Some(path), Err(e)) => {
            println!("  config:    {} (ERROR: {e})", path.display());
        }
        (None, _) => println!("  config:    (none — env-live/fake path)"),
    }
    let routed_cfg = routed.as_ref().ok().and_then(|v| v.as_ref());
    if let Some(cfg) = routed_cfg {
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
        // Explicit --online: endpoint probe only (GET /models or the
        // Ollama tags API) — never a model/completion call. A failed
        // probe is a diagnostic line; doctor still exits 0.
        let api_key = env_nonempty("PRIMECORTEX_API_KEY").unwrap_or_default();
        if slug == "ollama" {
            let trimmed = base.trim_end_matches('/');
            let ollama_base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
            match primecortex_provider::probe_ollama(ollama_base).await {
                Ok(models) => {
                    println!("  online:    probe ok — {} ollama model(s)", models.len());
                    for m in &models {
                        println!("             {} [{}]", m.name, m.capabilities.join(", "));
                    }
                    println!("  verdict:   config complete; endpoint reachable");
                }
                Err(e) => {
                    println!("  online:    probe failed — endpoint unreachable ({e})");
                    println!("  verdict:   config set, but endpoint probe failed");
                }
            }
        } else {
            match primecortex_provider::probe_openai_models(&base, &api_key).await {
                Ok(ids) => {
                    println!(
                        "  online:    probe ok — GET /models returned {} model(s)",
                        ids.len()
                    );
                    println!("  verdict:   config complete; endpoint reachable");
                }
                Err(e) => {
                    println!("  online:    probe failed — endpoint unreachable ({e})");
                    println!("  verdict:   config set, but endpoint probe failed");
                }
            }
        }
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
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let workdir = cwd(&flags);
    let token = primecortex_cli::web::web_token_from_env();
    let mut web_cfg = with_self_refine(agent_config(flags.reasoning.as_deref()), flags.self_refine);
    attach_learning(
        &mut web_cfg,
        &flags,
        &store,
        &dir,
        pick_provider_for_review(&flags),
    );
    if let Ok(rules) =
        primecortex_core::PolicyRuleSet::load_default(Some(&dir), Some(Path::new(&workdir)))
        && !rules.rules.is_empty()
    {
        web_cfg.guardrails.rules = Some(rules);
    }
    let teams = Arc::new(
        primecortex_orchestrate::TeamStore::open(&dir)
            .map_err(|e| anyhow::anyhow!("open teams store: {e}"))?,
    );
    let routines = Arc::new(
        primecortex_orchestrate::RoutineStore::open(&dir)
            .map_err(|e| anyhow::anyhow!("open routines store: {e}"))?,
    );
    let remote_hub = Arc::new(primecortex_cli::web::RemoteHub::new());
    let subagents_mgr = primecortex_core::SubagentManager::new();
    let inbox_store = Arc::new(
        primecortex_orchestrate::InboxStore::open(&dir)
            .map_err(|e| anyhow::anyhow!("open inbox store: {e}"))?,
    );
    let shared_vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    let team_sync_store = Arc::new(
        primecortex_vault::TeamSyncStore::open(&dir, shared_vault)
            .map_err(|e| anyhow::anyhow!("open team sync store: {e}"))?,
    );
    let runner = Arc::new(
        primecortex_cli::web::AgentTurnRunner::new(
            Arc::clone(&provider),
            tools.clone(),
            web_cfg.clone(),
        )
        .with_store(Arc::clone(&store))
        .with_remote(remote_hub.clone())
        .with_data_dir(dir.clone())
        .with_subagents_manager(Arc::clone(&subagents_mgr))
        .with_inbox(Arc::clone(&inbox_store))
        .with_team_sync(Arc::clone(&team_sync_store))
        .with_fake_locked(flags.fake),
    );
    let assistants: Arc<primecortex_orchestrate::AssistantStore> = Arc::new(
        primecortex_orchestrate::open_assistant_store(&dir)
            .map_err(|e| anyhow::anyhow!("open assistants store: {e}"))?,
    );
    let depth = flags
        .delegation_depth
        .unwrap_or_else(primecortex_cli::web::delegation_depth_from_env);
    let skills_root = skills_dir(&dir);
    let _ = primecortex_skills::SkillRegistry::seed_builtin_skills(&skills_root);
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
        .with_teams(teams)
        .with_routines(routines)
        .with_data_dir(dir.clone())
        .with_memory(Arc::new(std::sync::Mutex::new(open_memory_store(&dir)?)))
        .with_skills_dir(skills_root)
        .with_schedules(Arc::new(open_job_registry(&dir)?))
        .with_delegation_depth(depth)
        .with_subagents_manager(subagents_mgr)
        .with_inbox(inbox_store)
        .with_team_sync(team_sync_store)
        .with_remote_hub(remote_hub)
        .with_auth(Arc::new(primecortex_cli::web::auth::AuthManager::from_env())),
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

/// `primecortex auth hash-password [PASSWORD]` — generate a PBKDF2-HMAC-SHA256
/// hash (`$pbkdf2-sha256$i=600000$...`) for `PRIMECORTEX_ADMIN_PASSWORD_HASH`.
fn cmd_auth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "hash-password" | "hash" => {
            let pw = if let Some(p) = args.get(1) {
                p.clone()
            } else {
                use std::io::Read;
                eprintln!("Enter password to hash (Ctrl-D to finish):");
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf.trim_end_matches(&['\r', '\n'][..]).to_owned()
            };
            let hash = primecortex_cli::web::auth::hash_password(&pw)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{hash}");
            Ok(())
        }
        _ => {
            eprintln!("Usage: primecortex auth hash-password [PASSWORD]");
            Ok(())
        }
    }
}

/// `primecortex telegram [--fake] [--data-dir DIR] [--cwd DIR] [--model M] [--approve-all|--deny-gated]`.
///
/// Real Bot API gateway by long-polling (`getUpdates`): every
/// allowed text message runs as one agent turn through the same
/// central builders as `run`/`repl` (`build_agent`, tool registry
/// incl. MCP, session store) and the answer goes back chunked via
/// `sendMessage`. The bot token comes **only** from
/// `$PRIMECORTEX_TELEGRAM_BOT_TOKEN` (never a flag/file/log) and the
/// chat-id allowlist `$PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS` is
/// mandatory — empty/unset/unparseable refuses to start. The API
/// base (`$PRIMECORTEX_TELEGRAM_API_BASE`, default
/// `https://api.telegram.org`) points at a loopback mock in tests.
/// No webhook, no inline buttons — plain text long-poll only.
async fn cmd_telegram(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    // Gate first, before any store/provider setup: no allowlist, no
    // start (no silent open mode). Token next, also env-only.
    let allowlist = primecortex_cli::telegram::parse_allowlist(
        env_nonempty("PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let token =
        primecortex_cli::telegram::bot_token_from_env().map_err(|e| anyhow::anyhow!("{e}"))?;
    let api_base = primecortex_cli::telegram::api_base_from_env();
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let workdir = cwd(&flags);
    let slug = provider.slug().to_owned();
    let model = provider.default_model().to_owned();

    // The agent factory is the central `build_agent` (same approver,
    // learning layer, compactor and sink as run/repl) specialised on
    // the chat's current session; `/new` rebuilds against a fresh
    // session because the driver drops the dead slot.
    let provider_for_build = Arc::clone(&provider);
    let tools_for_build = Arc::clone(&tools);
    let store_for_build = Arc::clone(&store);
    let build = move |session: Session| -> Agent {
        build_agent(
            Arc::clone(&provider_for_build),
            Arc::clone(&tools_for_build),
            &flags,
            &store_for_build,
            &session,
        )
    };
    let workdir_for_new = workdir.clone();
    let new_session =
        move || Session::new_draft(slug.clone(), model.clone(), workdir_for_new.clone());
    let driver = Arc::new(primecortex_cli::telegram::AgentDriver::new(
        build,
        new_session,
        workdir,
    ));
    let client = primecortex_cli::telegram::TelegramClient::new(api_base, token);
    let cfg = primecortex_cli::telegram::GatewayConfig::new(allowlist, dir);
    primecortex_cli::telegram::run_gateway(cfg, client, driver).await
}

fn build_gateway_driver(
    flags: Flags,
    _dir: &Path,
    tools: Arc<ToolRegistry>,
    provider: Arc<dyn Provider>,
    store: Arc<SessionStore>,
) -> Arc<primecortex_cli::gateways::AgentGatewayDriver> {
    let workdir = cwd(&flags);
    let slug = provider.slug().to_owned();
    let model = provider.default_model().to_owned();
    let build = move |session: Session| -> Agent {
        build_agent(
            Arc::clone(&provider),
            Arc::clone(&tools),
            &flags,
            &store,
            &session,
        )
    };
    let workdir_for_new = workdir.clone();
    let new_session =
        move || Session::new_draft(slug.clone(), model.clone(), workdir_for_new.clone());
    Arc::new(primecortex_cli::gateways::AgentGatewayDriver::new(
        build,
        new_session,
        workdir,
    ))
}

async fn cmd_discord(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist(
        env_nonempty("PRIMECORTEX_DISCORD_ALLOWED_CHANNELS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let token = env_nonempty("PRIMECORTEX_DISCORD_BOT_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_DISCORD_BOT_TOKEN is unset"))?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let cfg = primecortex_cli::gateways::discord::DiscordConfig {
        token,
        allowlist,
        ws_url: env_nonempty("PRIMECORTEX_DISCORD_WS_URL")
            .unwrap_or_else(|| primecortex_cli::gateways::discord::DEFAULT_DISCORD_WS.to_owned()),
        api_base: env_nonempty("PRIMECORTEX_DISCORD_API_BASE")
            .unwrap_or_else(|| primecortex_cli::gateways::discord::DEFAULT_DISCORD_API.to_owned()),
        max_events: u64::MAX,
    };
    primecortex_cli::gateways::discord::run_discord_gateway(cfg, driver).await
}

async fn cmd_slack(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist(
        env_nonempty("PRIMECORTEX_SLACK_ALLOWED_CHANNELS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let bot_token = env_nonempty("PRIMECORTEX_SLACK_BOT_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_SLACK_BOT_TOKEN is unset"))?;
    let signing_secret = env_nonempty("PRIMECORTEX_SLACK_SIGNING_SECRET")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_SLACK_SIGNING_SECRET is unset"))?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let host = flags.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.port.unwrap_or(8766);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state = primecortex_cli::gateways::slack::SlackState {
        bot_token,
        signing_secret,
        allowlist,
        api_base: env_nonempty("PRIMECORTEX_SLACK_API_BASE")
            .unwrap_or_else(|| primecortex_cli::gateways::slack::DEFAULT_SLACK_API.to_owned()),
        http: primecortex_cli::gateways::slack::default_slack_http(),
        driver,
    };
    primecortex_cli::gateways::slack::run_slack_gateway(&bind, state).await
}

async fn cmd_nextcloud_talk(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let base_url = env_nonempty("PRIMECORTEX_NEXTCLOUD_URL")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_NEXTCLOUD_URL is required"))?;
    let allowed_rooms: Vec<String> = env_nonempty("PRIMECORTEX_NEXTCLOUD_ALLOWED_ROOMS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let allowed_users: Vec<String> = env_nonempty("PRIMECORTEX_NEXTCLOUD_ALLOWED_USERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let cfg = primecortex_cli::gateways::nextcloud_talk::NextcloudTalkConfig {
        base_url,
        ocs_api_version: env_nonempty("PRIMECORTEX_NEXTCLOUD_OCS_VERSION")
            .unwrap_or_else(|| "v1".to_owned()),
        username: env_nonempty("PRIMECORTEX_NEXTCLOUD_USER").unwrap_or_default(),
        app_password: env_nonempty("PRIMECORTEX_NEXTCLOUD_APP_PASSWORD").unwrap_or_default(),
        bot_secret: env_nonempty("PRIMECORTEX_NEXTCLOUD_BOT_SECRET").unwrap_or_default(),
        bot_user_id: env_nonempty("PRIMECORTEX_NEXTCLOUD_BOT_USER").unwrap_or_default(),
        allowed_rooms,
        allowed_users,
        routing_table_path: env_nonempty("PRIMECORTEX_NEXTCLOUD_ROUTING_TABLE")
            .map(std::path::PathBuf::from),
        enable_tts_replies: env_nonempty("PRIMECORTEX_NEXTCLOUD_TTS_REPLIES")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        auto_reset_call_status: true,
    };
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let host = flags.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.port.unwrap_or(8768);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state =
        primecortex_cli::gateways::nextcloud_talk::NextcloudTalkState::new(cfg, driver, None);
    primecortex_cli::gateways::nextcloud_talk::run_nextcloud_talk_gateway(&bind, state).await
}

async fn cmd_whatsapp(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist(
        env_nonempty("PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let access_token = env_nonempty("PRIMECORTEX_WHATSAPP_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_TOKEN is unset"))?;
    let phone_number_id = env_nonempty("PRIMECORTEX_WHATSAPP_PHONE_ID")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_PHONE_ID is unset"))?;
    let verify_token = env_nonempty("PRIMECORTEX_WHATSAPP_VERIFY_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_VERIFY_TOKEN is unset"))?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let host = flags.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.port.unwrap_or(8767);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state = primecortex_cli::gateways::whatsapp::WhatsAppState {
        access_token,
        phone_number_id,
        verify_token,
        app_secret: env_nonempty("PRIMECORTEX_WHATSAPP_APP_SECRET"),
        allowlist,
        api_base: env_nonempty("PRIMECORTEX_WHATSAPP_API_BASE").unwrap_or_else(|| {
            primecortex_cli::gateways::whatsapp::DEFAULT_WHATSAPP_API.to_owned()
        }),
        http: primecortex_cli::gateways::whatsapp::default_whatsapp_http(),
        driver,
    };
    primecortex_cli::gateways::whatsapp::run_whatsapp_gateway(&bind, state).await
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
    use primecortex_orchestrate::HandoffStore;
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
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            let cfg = with_self_refine(agent_config(flags.reasoning.as_deref()), flags.self_refine);
            let pid = std::process::id();
            let mut handled = 0usize;
            eprintln!(
                "primecortex handoff daemon: pid {pid} watching {} (local only, no cloud)",
                dir.display()
            );
            loop {
                let heartbeat = primecortex_orchestrate::handoff::DaemonStatus {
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
                                goal: None,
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
                println!(
                    "server {name}: {}",
                    report.negotiated.describe(report.requested_mode)
                );
                for tool in &report.registered {
                    println!("  {tool} (direct)");
                }
                for tool in &report.deferred {
                    println!("  {tool} (deferred — activate via tool_search)");
                }
                for (tool, mode) in &report.skipped {
                    println!("  {tool} (skipped: exposure {mode:?} not wired)");
                }
                if report.registered.is_empty()
                    && report.deferred.is_empty()
                    && report.skipped.is_empty()
                {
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
        "list" => {
            let items = primecortex_cli::integrations::list_mcp_summaries(&dir)?;
            if items.is_empty() {
                println!(
                    "no MCP servers configured in {} — run `primecortex mcp catalog` or `primecortex setup`",
                    mcp_config_path(&dir).display()
                );
                return Ok(());
            }
            for s in items {
                let auth = if s.has_auth {
                    format!(" auth={}", s.auth_preview)
                } else {
                    String::new()
                };
                let args_str = if s.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", s.args.join(" "))
                };
                println!(
                    "  {:<15} [{:<5}] {:<8} {}{}{}",
                    s.name, s.transport, s.exposure, s.target, args_str, auth
                );
            }
            Ok(())
        }
        "catalog" => {
            for p in primecortex_cli::integrations::MCP_PRESETS {
                let tok = if p.requires_token { " [token]" } else { "" };
                println!(
                    "  {:<14} ({:<5}) [{:<12}]{} — {}",
                    p.id, p.transport, p.category, tok, p.description
                );
            }
            println!("\nInstall any preset: primecortex mcp install <id> [--token TOKEN]");
            Ok(())
        }
        "install" => {
            let Some(preset_id) = flags.positional.first() else {
                eprintln!("usage: primecortex mcp install <preset-id> [--token TOKEN] [--direct]");
                std::process::exit(2);
            };
            let direct = rest.iter().any(|a| a == "--direct");
            let token = rest
                .windows(2)
                .find(|w| w[0] == "--token" || w[0] == "--auth")
                .map(|w| w[1].as_str());
            let srv = primecortex_cli::integrations::install_mcp_preset(
                &dir,
                preset_id,
                token,
                if direct { Some(false) } else { None },
            )?;
            println!(
                "installed MCP preset `{}` into {} (exposure: {})",
                srv.name,
                mcp_config_path(&dir).display(),
                srv.exposure.as_str()
            );
            Ok(())
        }
        "add" => {
            if flags.positional.len() < 2 {
                eprintln!(
                    "usage: primecortex mcp add <name> <url-or-command> [args...] [--auth TOKEN] [--deferred]"
                );
                std::process::exit(2);
            }
            let name = &flags.positional[0];
            let target = &flags.positional[1];
            let extra_args: Vec<String> = flags.positional[2..].to_vec();
            let deferred = rest.iter().any(|a| a == "--deferred");
            let auth = rest
                .windows(2)
                .find(|w| w[0] == "--auth" || w[0] == "--token")
                .map(|w| w[1].clone());
            let srv = primecortex_cli::integrations::add_custom_mcp(
                &dir, name, target, extra_args, auth, deferred,
            )?;
            println!(
                "added MCP server `{}` ({}) to {}",
                srv.name,
                srv.transport.as_str(),
                mcp_config_path(&dir).display()
            );
            Ok(())
        }
        "remove" | "rm" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex mcp remove <name>");
                std::process::exit(2);
            };
            if primecortex_cli::integrations::remove_mcp_server(&dir, name)? {
                println!("removed MCP server `{name}`");
            } else {
                println!("MCP server `{name}` was not configured");
            }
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
                "unknown mcp subcommand: {other}\nusage: primecortex mcp list|catalog|install|add|remove|tools|serve [--data-dir DIR] [--cwd DIR]"
            );
            std::process::exit(2);
        }
    }
}

fn cmd_github(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "status" => {
            let st = primecortex_cli::integrations::github_status(&dir);
            println!(
                "github: connected={} source={} token={} mcp={} gh_cli={}",
                st.connected,
                st.source,
                if st.token_preview.is_empty() {
                    "none"
                } else {
                    &st.token_preview
                },
                st.mcp_enabled,
                st.gh_cli_available
            );
            Ok(())
        }
        "connect" => {
            let direct = rest.iter().any(|a| a == "--direct");
            let token = if let Some(tok) = flags.positional.first() {
                tok.clone()
            } else if let Some((tok, src)) =
                primecortex_cli::integrations::detect_ambient_github_token()
            {
                println!("detected GitHub token from {src}");
                tok
            } else {
                eprintln!(
                    "usage: primecortex github connect <PAT>\n\
                     (or log in with `gh auth login` / set GITHUB_TOKEN and run `primecortex github connect`)"
                );
                std::process::exit(2);
            };
            let st = primecortex_cli::integrations::connect_github(&dir, &token, direct)?;
            println!(
                "connected GitHub ({}) and enabled official GitHub Remote MCP in {}",
                st.token_preview,
                mcp_config_path(&dir).display()
            );
            Ok(())
        }
        "disconnect" => {
            primecortex_cli::integrations::disconnect_github(&dir)?;
            println!("disconnected GitHub and removed github MCP entry");
            Ok(())
        }
        other => {
            eprintln!(
                "unknown github subcommand: {other}\nusage: primecortex github status|connect [PAT]|disconnect"
            );
            std::process::exit(2);
        }
    }
}

fn cmd_setup(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    primecortex_cli::integrations::run_setup_wizard(&dir)
}

fn kind_label(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
        MemoryKind::Insight => "insight",
    }
}

fn parse_kind(text: &str) -> anyhow::Result<MemoryKind> {
    match text.to_lowercase().as_str() {
        "fact" => Ok(MemoryKind::Fact),
        "preference" => Ok(MemoryKind::Preference),
        "lesson" => Ok(MemoryKind::Lesson),
        "procedure" => Ok(MemoryKind::Procedure),
        "insight" => Ok(MemoryKind::Insight),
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
            // ExpeL insights first (kind=insight, with importance count),
            // then lesson-kind entries. Both are "lessons" for the user;
            // the insight count is the ExpeL importance signal.
            let insights_q = primecortex_memory::RecallQuery::at("", now);
            let insights = store
                .recall_scored(&insights_q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .into_iter()
                .filter(|h| h.entry.kind == MemoryKind::Insight)
                .collect::<Vec<_>>();
            if !insights.is_empty() {
                println!("insights (expeL):");
                for hit in &insights {
                    println!(
                        "{} [count={}] {}",
                        hit.entry.id,
                        hit.entry.insight_count.unwrap_or(0),
                        hit.entry.text
                    );
                }
            }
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
        "link" => {
            // `memory link <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id> [--weight W]`
            let pos = &flags.positional;
            if pos.len() < 3 {
                eprintln!(
                    "usage: primecortex memory link <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id> [--weight W]"
                );
                std::process::exit(2);
            }
            let relation = primecortex_memory::RelationKind::from_str_lossy(&pos[1]);
            let weight = flags.score.unwrap_or(1.0);
            store
                .add_relation(&pos[0], relation, &pos[2], weight)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "linked {} -[{}]-> {} (weight {weight})",
                pos[0],
                relation.as_str(),
                pos[2]
            );
            Ok(())
        }
        "unlink" => {
            // `memory unlink <from-id> <relation> <to-id>`
            let pos = &flags.positional;
            if pos.len() < 3 {
                eprintln!(
                    "usage: primecortex memory unlink <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id>"
                );
                std::process::exit(2);
            }
            let relation = primecortex_memory::RelationKind::from_str_lossy(&pos[1]);
            let removed = store
                .remove_relation(&pos[0], relation, &pos[2])
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{} {} -[{}]-> {}",
                if removed { "unlinked" } else { "no such edge:" },
                pos[0],
                relation.as_str(),
                pos[2]
            );
            Ok(())
        }
        "edges" => {
            // `memory edges <id>` — outgoing + incoming edges of one entry.
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex memory edges <id>");
                std::process::exit(2);
            };
            let outgoing = store.relations_of(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let incoming = store.relations_to(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            if outgoing.is_empty() && incoming.is_empty() {
                println!("no edges for {id}");
                return Ok(());
            }
            for r in &outgoing {
                println!(
                    "{} -[{} w={:.2}]-> {}",
                    r.entry_id,
                    r.relation.as_str(),
                    r.weight,
                    r.target_id
                );
            }
            for r in &incoming {
                println!(
                    "{} -[{} w={:.2}]-> {}",
                    r.entry_id,
                    r.relation.as_str(),
                    r.weight,
                    r.target_id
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
        "reflect" => {
            // `memory reflect [--force]` — Generative-Agents periodic
            // reflection: when the importance sum over the newest
            // entries crosses the threshold (or --force), the
            // reflector writes a reflection citing evidence ids.
            let force = flags.force || flags.positional.iter().any(|a| a == "--force");
            let window = flags.limit.unwrap_or(12);
            let recent = store
                .recent_entries(window)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let due = primecortex_core::reflection_due(
                &recent,
                window,
                primecortex_core::REFLECTION_IMPORTANCE_THRESHOLD,
            );
            if due.is_none() && !force {
                let sum = primecortex_core::importance_sum_recent(&recent, window);
                println!(
                    "no reflection due (importance sum {sum} over {window} newest < threshold {}); use --force to reflect anyway",
                    primecortex_core::REFLECTION_IMPORTANCE_THRESHOLD
                );
                return Ok(());
            }
            let (trigger, sum, win) = match due {
                Some((s, w)) => (
                    primecortex_core::ReflectionTrigger::ImportanceSum { sum: s, window: w },
                    s,
                    w,
                ),
                None => (
                    primecortex_core::ReflectionTrigger::Manual,
                    primecortex_core::importance_sum_recent(&recent, window),
                    window.min(recent.len()),
                ),
            };
            let provider = pick_provider_for_review(&flags);
            let reflector = primecortex_core::Reflector::new(provider);
            let sessions = primecortex_core::SessionStore::open(dir.join(SESSION_DB_NAME))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let reflection = reflector
                .reflect_on_memories(&sessions, &store, "memory-reflect", trigger, win)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match reflection {
                Some(r) => {
                    println!(
                        "reflection written (sum={sum}, window={win}, evidence={}): {}",
                        r.evidence_ids.len(),
                        r.text
                    );
                    Ok(())
                }
                None => {
                    println!("memory is empty; nothing to reflect on");
                    Ok(())
                }
            }
        }
        "insight" => {
            // `memory insight <add|edit|upvote|downvote> <id?> "<text>"`
            let pos = &flags.positional;
            let op_name = pos.first().map(String::as_str).unwrap_or("");
            let text = pos.get(2).cloned().unwrap_or_default();
            let id = pos.get(1).cloned();
            let op = match op_name {
                "add" => primecortex_memory::InsightOp::Add {
                    text: pos.get(1).cloned().unwrap_or_default(),
                },
                "edit" => primecortex_memory::InsightOp::Edit { text },
                "upvote" => primecortex_memory::InsightOp::Upvote,
                "downvote" => primecortex_memory::InsightOp::Downvote,
                other => {
                    eprintln!(
                        "usage: primecortex memory insight add \"<text>\"|edit <id> \"<text>\"|upvote <id>|downvote <id> (got {other:?})"
                    );
                    std::process::exit(2);
                }
            };
            let result = primecortex_memory::apply_insight_op(&store, id.as_deref(), op)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match result {
                Some(kept) => {
                    println!("insight {kept} updated");
                    Ok(())
                }
                None => {
                    println!("insight deleted (count reached 0)");
                    Ok(())
                }
            }
        }
        other => {
            eprintln!(
                "unknown memory subcommand: {other}\nusage: primecortex memory recall \"<query>\" [--limit N] [--vector]|add [--kind …] \"<text>\"|lessons|list|embed|link <from> <relation> <to>|unlink <from> <relation> <to>|edges <id>"
            );
            std::process::exit(2);
        }
    }
}

/// `primecortex reflect list [--session ID] | show <n>`
/// Episodic reflection buffer (Reflexion). `list` shows newest first;
/// `show <n>` prints reflection n (0 = newest) in full with evidence.
async fn cmd_reflect(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let session_id = flags
        .session
        .clone()
        .or_else(|| flags.positional.first().filter(|_| sub == "list").cloned())
        .unwrap_or_default();
    let limit = flags.limit.unwrap_or(20).min(100);
    let reflections = store
        .list_reflections(&session_id, limit)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" => {
            if reflections.is_empty() {
                println!("no reflections stored");
                return Ok(());
            }
            for (i, r) in reflections.iter().enumerate() {
                println!(
                    "[{i}] {} trigger={} evidence={} @{}: {}",
                    r.session_id,
                    r.trigger.label(),
                    r.evidence_ids.len(),
                    r.created_at,
                    r.text.chars().take(160).collect::<String>()
                );
            }
            Ok(())
        }
        "show" => {
            let n: usize = flags
                .positional
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let Some(r) = reflections.get(n) else {
                eprintln!(
                    "reflection index {n} out of range ({} stored)",
                    reflections.len()
                );
                std::process::exit(2);
            };
            println!("session: {}", r.session_id);
            println!("trigger: {}", r.trigger.label());
            if !r.evidence_ids.is_empty() {
                println!("evidence: {}", r.evidence_ids.join(", "));
            }
            println!("created_at: {}", r.created_at);
            println!("\n{}", r.text);
            Ok(())
        }
        other => {
            eprintln!("usage: primecortex reflect list [--session ID]|show <n> (got {other:?})");
            std::process::exit(2);
        }
    }
}

/// `primecortex playbook list | show <id> | prune | curate`
/// ACE evolving playbook over the memory store (tagged lessons).
async fn cmd_playbook(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_memory_store(&dir)?;
    match sub {
        "list" => {
            let entries =
                primecortex_memory::load_playbook(&store).map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("playbook is empty (no playbook-tagged lessons)");
                return Ok(());
            }
            for e in &entries {
                println!(
                    "{} [{}] {} (helpful={} harmful={} updated={})",
                    e.id, e.heading, e.bullet, e.helpful, e.harmful, e.updated_at
                );
            }
            Ok(())
        }
        "show" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex playbook show <id>");
                std::process::exit(2);
            };
            let entry = store
                .get(id)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .ok_or_else(|| anyhow::anyhow!("memory entry not found: {id}"))?;
            println!("id: {}", entry.id);
            println!("kind: {}", kind_label(entry.kind));
            println!("tags: {}", entry.tags.join(", "));
            println!("confidence: {:.2}", entry.confidence);
            println!("\n{}", entry.text);
            Ok(())
        }
        "prune" => {
            // Grow-and-refine: dedupe + prune harmful>=2 / harmful>helpful.
            let entries =
                primecortex_memory::load_playbook(&store).map_err(|e| anyhow::anyhow!("{e}"))?;
            let (kept, removed) = primecortex_memory::prune_playbook(&entries);
            let kept_count = primecortex_memory::persist_playbook(&store, &kept)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "playbook refined: kept {kept_count} entries, removed {removed} (duplicates merged / harmful pruned)"
            );
            Ok(())
        }
        "curate" => {
            // ACE Curator cycle: merge fresh lessons as a delta,
            // grow-and-refine prune when over threshold — the SAME
            // path the agent runs post-turn when the playbook
            // reports needs_refine (reflect_after_turn), triggered
            // manually here with store-lesson candidates.
            //
            // Distillation fills the playbook: when a REAL reviewer
            // provider is configured, `distill_lessons` asks it to
            // draft bullets from the fresh lessons (real LLM
            // distillation). Without one (fake/unconfigured), the
            // deterministic path merges the store lessons directly
            // — and says so. (The post-turn agent auto-loop stays
            // deterministic; this is the manual CLI enrichment.)
            let stored = playbook_lesson_candidates(&store)?;
            let reviewer = pick_provider_for_review(&flags);
            let (candidates, how) = if reviewer.slug() != "fake" && !stored.is_empty() {
                let tail = stored
                    .iter()
                    .map(|e| format!("{}: {}", e.heading, e.bullet))
                    .collect::<Vec<_>>()
                    .join("\n");
                let distilled = primecortex_memory::distill_lessons(
                    &tail,
                    "manual playbook curate (fresh lessons)",
                    Some(&reviewer),
                )
                .await;
                let is_template_fallback = distilled.len() == 1
                    && distilled[0].heading == "Lessons"
                    && distilled[0].bullet.starts_with("Outcome was");
                if is_template_fallback {
                    (
                        stored,
                        "reviewer distillation unavailable/empty — deterministic store-lesson merge"
                            .to_owned(),
                    )
                } else {
                    (
                        distilled,
                        "reviewer-provider LLM distillation (distill_lessons)".to_owned(),
                    )
                }
            } else {
                (
                    stored,
                    "deterministic store-lesson merge (no real reviewer provider configured)"
                        .to_owned(),
                )
            };
            println!("[playbook] curate via {how}");
            let (kept, added, merged, pruned) =
                primecortex_memory::curator_cycle(&store, &candidates)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "playbook curate: kept {kept} entries, added {added}, merged {merged}, pruned {pruned}"
            );
            Ok(())
        }
        other => {
            eprintln!("usage: primecortex playbook list|show <id>|prune|curate (got {other:?})");
            std::process::exit(2);
        }
    }
}

/// Fresh-lesson candidates for `playbook curate`: recent `Lesson`
/// memory entries that are not playbook-tagged yet (capped,
/// newest-first recall order). The Curator decides via delta
/// merge (dedupe/contradiction) what actually lands — this only
/// proposes.
fn playbook_lesson_candidates(
    store: &primecortex_memory::MemoryStore,
) -> anyhow::Result<Vec<primecortex_memory::PlaybookEntry>> {
    let recent = store.recall("", 50).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(recent
        .into_iter()
        .filter(|e| {
            e.kind == MemoryKind::Lesson
                && !e
                    .tags
                    .iter()
                    .any(|t| t == primecortex_memory::playbook::PLAYBOOK_TAG)
        })
        .take(10)
        .map(|e| primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Lessons".to_owned(),
            bullet: e.text.chars().take(300).collect(),
            helpful: 0,
            harmful: 0,
            updated_at: e.last_used_at,
        })
        .collect())
}

fn load_skills(dir: &Path) -> anyhow::Result<SkillRegistry> {
    let root = skills_dir(dir);
    let team_dir = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir());
    let ws_dir = std::env::current_dir()
        .ok()
        .map(|d| d.join(".primecortex").join("skills"))
        .filter(|p| p.is_dir());
    if !root.exists() && team_dir.is_none() && ws_dir.is_none() {
        return Ok(SkillRegistry::new());
    }
    let reg = SkillRegistry::load_layered(&root, ws_dir.as_deref(), team_dir.as_deref())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Isolation is visible, never silent: broken/duplicate files are
    // skipped by the loader; surface each warning plus the count so
    // operators (and the turn path) can see what did not load.
    if !reg.load_warnings().is_empty() {
        for warning in reg.load_warnings() {
            eprintln!("warning: skipped invalid skill file: {warning}");
        }
        eprintln!(
            "warning: skipped {} invalid skill file(s) under {}",
            reg.skipped_count(),
            root.display()
        );
    }
    Ok(reg)
}

async fn cmd_skills(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest_all: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--force` is scoped to `promote` here (audit-high override);
    // peel it before the shared Flags parser rejects unknown flags.
    let force_promote = rest_all.iter().any(|a| a == "--force");
    let rest_owned: Vec<String> = rest_all
        .iter()
        .filter(|a| *a != "--force")
        .cloned()
        .collect();
    let rest: &[String] = &rest_owned;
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
            let picked = reg.select_for_project(&prompt, Some(&cwd(&flags)));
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
            // Name is a store slug: traversal/control names refused
            // before any lookup or save touches a path.
            if let Err(e) = primecortex_skills::validate_skill_name(&name) {
                eprintln!("{e}");
                std::process::exit(2);
            }
            let score = flags.score.or_else(|| scan_score(rest));
            let Some(score) = score else {
                eprintln!("pass --score <0..1> (eval score); promotion is refused without one");
                std::process::exit(2);
            };
            // The claimed score alone is never trusted: it must be a
            // finite 0..=1 value (NaN/inf/999 refused here AND in the
            // library gate `promote_if_better`), clear the threshold,
            // and beat the incumbent (checked below).
            if !primecortex_skills::is_valid_eval_score(score) {
                eprintln!("invalid score {score}: must be finite and in 0..=1 (promotion refused)");
                std::process::exit(2);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let Some(existing) = reg.get(&name).cloned() else {
                eprintln!("skill {name:?} not found under {}", root.display());
                std::process::exit(1);
            };
            // Audit gate: a skill with high-severity prose-malware
            // findings (front-matter or body) is not promoted on a
            // claimed score alone — `--force` overrides explicitly.
            let findings = primecortex_skills::audit_document(&existing, &name);
            if primecortex_skills::has_high(&findings) && !force_promote {
                eprintln!(
                    "promotion refused: skill {name:?} has {} high-severity audit finding(s) \
                     (front-matter + body scan); fix the skill or pass --force",
                    findings
                        .iter()
                        .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                        .count()
                );
                for f in findings
                    .iter()
                    .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                {
                    eprintln!(
                        "{}:{}: [{}] {}: {}",
                        f.file,
                        f.line,
                        f.severity.as_str(),
                        f.pattern,
                        f.excerpt
                    );
                }
                std::process::exit(1);
            }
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
        "extract" => {
            // Usage: skills extract <name> [--text TEXT|--file PATH]
            // (transcript from stdin when neither is given).
            // Distills exactly ONE candidate skill from the
            // transcript and writes it INACTIVE (status candidate);
            // promotion stays eval-gated via `skills promote`.
            // No auto-activate, ever.
            let name = flags.positional.first().cloned().ok_or_else(|| {
                anyhow::anyhow!("usage: skills extract <name> [--text TEXT|--file PATH]")
            })?;
            if let Err(e) = primecortex_skills::validate_skill_name(&name) {
                eprintln!("{e} (no path separators, control characters or '..')");
                std::process::exit(2);
            }
            let transcript_text = if let Some(t) = &flags.text {
                t.clone()
            } else if let Some(f) = &flags.file {
                std::fs::read_to_string(f)
                    .map_err(|e| anyhow::anyhow!("read transcript {f}: {e}"))?
            } else {
                use std::io::Read as _;
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| anyhow::anyhow!("read transcript from stdin: {e}"))?;
                buf
            };
            let transcript = parse_transcript_text(&transcript_text);
            // Model-assisted distillation when a REAL provider is
            // configured for the reviewer role (routing config /
            // env-live). The fake wire (slug "fake") would only
            // echo scripted text as "instructions", so it maps to
            // the deterministic heuristic — the same fallback
            // extract_candidate_model_assisted uses internally on
            // empty/failed model replies.
            let reviewer = pick_provider_for_review(&flags);
            let provider = (reviewer.slug() != "fake").then_some(reviewer);
            let Some(skill) = primecortex_skills::extract_candidate_model_assisted(
                name.clone(),
                &transcript,
                provider.as_ref(),
                None,
            )
            .await
            else {
                eprintln!(
                    "could not extract a candidate: transcript needs at least one user \
                     message and one assistant message (role-tagged lines: [user]/[assistant])"
                );
                std::process::exit(1);
            };
            if skill.status != SkillStatus::Candidate {
                eprintln!(
                    "refusing to write non-candidate skill (status {:?})",
                    skill.status
                );
                std::process::exit(1);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            // Never silently overwrite: an existing ACTIVE skill is a
            // hard refusal (choose another name or promote/update via
            // the gated paths); an existing candidate is overwritten
            // only with a loud warning naming the loss.
            if let Some(existing) = reg.get(&name) {
                if existing.status == SkillStatus::Active {
                    eprintln!(
                        "refusing to extract over ACTIVE skill {name:?}: \
                         extraction never overwrites an active skill \
                         (pick a new name, or update/promote the existing skill explicitly)"
                    );
                    std::process::exit(1);
                }
                eprintln!(
                    "warning: overwriting existing candidate skill {name:?} with a fresh extraction"
                );
            }
            let doc = primecortex_skills::SkillDocument::from_skill(&skill, Vec::new());
            let path = reg.save(&root, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("candidate: {} (status: candidate, inactive)", skill.name);
            println!("id: {}", skill.name);
            println!("path: {}", path.display());
            println!(
                "promote with: primecortex skills promote {} --score E (eval-gated, >= {:.2})",
                skill.name,
                primecortex_skills::PROMOTION_THRESHOLD
            );
            Ok(())
        }
        "audit" => {
            // Usage: skills audit [<name>|all] [--context]
            // Heuristic prose-malware scan (primecortex-skills::audit):
            // SKILL.md bodies for one named skill or all installed
            // skills, plus cwd AGENTS.md/SOUL.md/CLAUDE.md with
            // --context. Exit 1 when any high finding exists, else 0.
            // This is a pattern linter, NOT an antivirus verdict.
            let target = flags
                .positional
                .first()
                .cloned()
                .unwrap_or_else(|| "all".to_owned());
            let root = skills_dir(&dir);
            let mut files: Vec<PathBuf> = Vec::new();
            if target == "all" {
                if root.is_dir() {
                    let mut entries: Vec<PathBuf> = Vec::new();
                    let read = std::fs::read_dir(&root)
                        .map_err(|e| anyhow::anyhow!("read skills dir {}: {e}", root.display()))?;
                    for entry in read {
                        entries.push(entry?.path());
                    }
                    entries.sort();
                    for path in entries {
                        if path.is_dir() {
                            let candidate = path.join("SKILL.md");
                            if candidate.is_file() {
                                files.push(candidate);
                            }
                        } else if path.extension().is_some_and(|x| x == "md") {
                            files.push(path);
                        }
                    }
                }
            } else {
                if let Err(e) = primecortex_skills::validate_skill_name(&target) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                let folder = root.join(&target).join("SKILL.md");
                let flat = root.join(format!("{target}.md"));
                if folder.is_file() {
                    files.push(folder);
                } else if flat.is_file() {
                    files.push(flat);
                } else {
                    eprintln!("skill {target:?} not found under {}", root.display());
                    std::process::exit(1);
                }
            }
            let mut findings: Vec<primecortex_skills::AuditFinding> = Vec::new();
            for file in &files {
                findings.extend(
                    primecortex_skills::audit_skill_file(file)
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                );
            }
            let mut scanned = files.len();
            if flags.context {
                let workdir = PathBuf::from(cwd(&flags));
                for name in primecortex_skills::AUDIT_CONTEXT_FILES {
                    let candidate = workdir.join(name);
                    if candidate.is_file() {
                        scanned += 1;
                        findings.extend(
                            primecortex_skills::audit_text_file(&candidate)
                                .map_err(|e| anyhow::anyhow!("{e}"))?,
                        );
                    }
                }
            }
            println!(
                "skills audit: heuristic prose-malware scan \
                 (pattern linter, not an antivirus verdict)"
            );
            for finding in &findings {
                println!(
                    "{}:{}: [{}] {}: {}",
                    finding.file,
                    finding.line,
                    finding.severity.as_str(),
                    finding.pattern,
                    finding.excerpt
                );
            }
            let high = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                .count();
            let medium = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::Medium)
                .count();
            let low = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::Low)
                .count();
            println!(
                "scanned {scanned} file(s); findings: {} (high: {high}, medium: {medium}, low: {low})",
                findings.len()
            );
            if high > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        "catalog" => {
            for tpl in SkillRegistry::curated_catalog() {
                println!("{} — {}", tpl.name, tpl.description);
            }
            Ok(())
        }
        "create" => {
            let p = &flags.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex skills create <name> \"<description>\"");
                std::process::exit(2);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let desc = p[1..].join(" ");
            let body = format!("# {}\n\n{desc}\n", p[0]);
            let saved = reg
                .create_template(&root, &p[0], &desc, Vec::new(), &body)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created candidate skill at {}", saved.display());
            Ok(())
        }
        "install" => {
            let Some(src) = flags.positional.first() else {
                eprintln!("usage: primecortex skills install <template-name|path-to-SKILL.md>");
                std::process::exit(2);
            };
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let src_path = Path::new(src);
            if src_path.exists() {
                let (doc, saved) = reg
                    .install_from_path(&root, src_path)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("installed skill `{}` at {}", doc.name, saved.display());
            } else if let Some(tpl) = SkillRegistry::curated_catalog()
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(src))
            {
                let wtu = tpl.when_to_use.iter().map(|s| (*s).to_owned()).collect();
                let saved = reg
                    .create_template(&root, tpl.name, tpl.description, wtu, tpl.instructions)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "installed curated skill `{}` as candidate at {}",
                    tpl.name,
                    saved.display()
                );
            } else {
                eprintln!("skill template or path `{src}` not found");
                std::process::exit(1);
            }
            Ok(())
        }
        "remove" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex skills remove <name>");
                std::process::exit(2);
            };
            let root = skills_dir(&dir);
            let mut reg = load_skills(&dir)?;
            let removed = reg
                .remove_from_disk(&root, name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed skill `{name}`")
                } else {
                    format!("skill `{name}` not found")
                }
            );
            Ok(())
        }
        other => {
            eprintln!(
                "unknown skills subcommand: {other}\nusage: primecortex skills list|catalog|install <name|path>|create <name> \"<desc>\"|remove <name>|select \"<prompt>\"|promote <name> --score E [--force]|show <name>|extract <name> [--text TEXT|--file PATH]|audit [<name>|all] [--context]"
            );
            std::process::exit(2);
        }
    }
}

/// Parse a plain-text transcript for `skills extract`: role-tagged
/// lines (`[user] ...`, `user: ...`, `### assistant ...`) start a
/// new message; other lines continue the current one. Text before
/// the first marker becomes a user message. No markers at all =
/// one user message (extraction then honestly refuses: a
/// candidate needs a user instruction AND assistant progress).
fn parse_transcript_text(text: &str) -> Vec<Message> {
    fn role_of(tag: &str) -> Option<Role> {
        match tag
            .trim()
            .trim_matches('#')
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            "system" => Some(Role::System),
            "tool" => Some(Role::Tool),
            _ => None,
        }
    }
    fn marker_role(line: &str) -> Option<(Role, &str)> {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some((tag, body)) = rest.split_once(']')
                && let Some(role) = role_of(tag)
            {
                return Some((role, body));
            }
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("###") {
            let rest = rest.trim_start();
            let tag: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
            if let Some(role) = role_of(&tag) {
                return Some((role, &rest[tag.len()..]));
            }
            return None;
        }
        for prefix in ["user", "assistant", "system", "tool"] {
            if let Some(rest) = trimmed.strip_prefix(prefix)
                && (rest.is_empty() || rest.starts_with(':') || rest.starts_with(' '))
                && let Some(role) = role_of(prefix)
            {
                return Some((role, rest.trim_start_matches([':', ' '])));
            }
        }
        None
    }
    let mut messages: Vec<Message> = Vec::new();
    let push_line = |messages: &mut Vec<Message>, role: Role, body: &str| {
        let body = body.trim();
        match messages.last_mut() {
            Some(last) if last.role == role => {
                if let Some(ContentPart::Text { text }) = last.content.last_mut()
                    && !body.is_empty()
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(body);
                }
            }
            _ => messages.push(Message {
                role,
                content: if body.is_empty() {
                    Vec::new()
                } else {
                    vec![ContentPart::Text {
                        text: body.to_owned(),
                    }]
                },
            }),
        }
    };
    for line in text.lines() {
        match marker_role(line) {
            Some((role, body)) => push_line(&mut messages, role, body),
            None => {
                if line.trim().is_empty() && messages.is_empty() {
                    continue;
                }
                // Continuation of the current message; preamble
                // before any marker becomes a user message.
                let role = messages.last().map_or(Role::User, |m| m.role);
                push_line(&mut messages, role, line);
            }
        }
    }
    messages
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
            // Heartbeat (--heartbeat SECONDS): wake prompt fired by
            // the ticker on its interval (first tick immediately).
            let heartbeat = flags.heartbeat.map(|secs| {
                Heartbeat::new(
                    "cli-heartbeat",
                    "Heartbeat: review open goals and recent failures, then continue autonomously.",
                    std::time::Duration::from_secs(secs.max(1)),
                )
            });
            let sched_sessions = open_session_store(&dir)?;
            let mut sched_cfg = flags_agent_config(&flags);
            attach_learning(
                &mut sched_cfg,
                &flags,
                &sched_sessions,
                &dir,
                pick_provider_for_review(&flags),
            );
            primecortex_cli::run_schedule_ticker(
                registry,
                primecortex_cli::TickerConfig::new(
                    pick_provider_for_role(&flags, flags_role(&flags))?,
                    ticker_tools,
                    sched_cfg,
                    approver_for(flags.approve_all, flags.deny_gated),
                    cwd(&flags),
                    std::time::Duration::from_secs(interval_secs),
                )
                .with_concurrency(flags.max_concurrent)
                .with_catch_up(catch_up)
                .with_heartbeat(heartbeat),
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
// goal / wave / rollback commands
// ---------------------------------------------------------------------------

/// `primecortex goal "<text>" [--session ID]` — start a goal turn:
/// persists the goal durably in the session row and runs one turn
/// with a goal system-prompt prefix. `goal show [--session ID]` /
/// `goal clear [--session ID]` read/remove it. Without `--session`
/// the most recently updated session is used; with none existing,
/// `goal "<text>"` creates a fresh session and `show`/`clear`
/// honestly report "no goal".
async fn cmd_goal(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `goal "<text>"` (no subcommand word) is the start form.
    let (action, text_args): (&str, Vec<String>) = match sub {
        "show" | "clear" => (sub, rest.to_vec()),
        _ => ("start", args.to_vec()),
    };
    let flags = parse_flags(&text_args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let cwd = cwd(&flags);

    let resolve_session = |store: &SessionStore| -> anyhow::Result<Option<Session>> {
        if let Some(id_text) = &flags.session {
            let id = parse_session_id(id_text)?;
            let (session, _) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(Some(session));
        }
        if let Some(id_text) = flags.positional.first()
            && action != "start"
            && let Ok(id) = id_text.parse::<SessionId>()
        {
            let (session, _) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(Some(session));
        }
        Ok(store
            .list()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .into_iter()
            .next())
    };

    match action {
        "show" => {
            match resolve_session(&store)? {
                Some(session) => match &session.goal {
                    Some(goal) => println!("goal {}: {goal}", session.id),
                    None => println!("no goal set for session {}", session.id),
                },
                None => println!("no sessions yet (no goal to show)"),
            }
            Ok(())
        }
        "clear" => {
            match resolve_session(&store)? {
                Some(session) => {
                    store
                        .set_goal(session.id, None)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    println!("goal cleared for session {}", session.id);
                }
                None => println!("no sessions yet (nothing to clear)"),
            }
            Ok(())
        }
        _ => {
            // start: goal text is the positional remainder (flags were
            // already extracted by parse_flags).
            if action == "start" && flags.positional.is_empty() {
                eprintln!(
                    "usage: primecortex goal \"<text>\" [--session ID] | goal show [--session ID] | goal clear [--session ID]"
                );
                std::process::exit(2);
            }
            let goal_text = flags.positional.join(" ");
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            let (mut session, mut history) = match resolve_session(&store)? {
                Some(existing) => {
                    let (_, h) = store
                        .load(existing.id)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    (existing, h)
                }
                None => (new_session(&provider, &cwd), Vec::new()),
            };
            session.goal = Some(goal_text.clone());
            store
                .save(&session, &history)
                .map_err(|e| anyhow::anyhow!("persist goal: {e}"))?;
            let mut cfg = flags_agent_config(&flags);
            attach_learning(
                &mut cfg,
                &flags,
                &store,
                &dir,
                pick_provider_for_review(&flags),
            );
            cfg.system = format!(
                "Goal (durable autonomy target): {goal_text}\n\n{}",
                cfg.system
            );
            let sink: Arc<dyn SessionSink> = Arc::new(PersistingSink {
                store: Arc::clone(&store),
                session: session.clone(),
            });
            let agent = Agent::new(provider, tools, cfg)
                .with_sink(sink)
                .with_approver(approver_for(flags.approve_all, flags.deny_gated));
            let ctx = ToolContext {
                cwd: cwd.clone(),
                session_id: session.id.to_string(),
            };
            match agent.run_turn(&mut history, goal_text.clone(), &ctx).await {
                Ok(out) => {
                    print_turn(&out);
                    println!("goal: {goal_text}");
                    println!("session: {}", session.id);
                    Ok(())
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}

/// `primecortex wave "<prompt>" [--agents N]` — run `run_wave_with`
/// for real: N parallel children (default 2) on the same prompt,
/// structured JSON outcomes on stdout. Ctrl-C cancels the wave token
/// (children report `cancelled`).
async fn cmd_wave(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let profile = profile_or_exit2(&flags);
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex wave \"<prompt>\" [--agents N] [--cwd DIR] [--data-dir DIR] [--fake] | wave <label=goal> [...] [--harness]"
        );
        std::process::exit(2);
    }
    // Labelled form (`wave a=<goal> b=<goal>`, sandbox/messaging path) is
    // selected by `--harness` or by every positional being a non-empty
    // `label=goal` spec; otherwise the one-prompt/`--agents N` form runs.
    let labelled = !flags.positional.is_empty()
        && flags.positional.iter().all(|spec| {
            spec.split_once('=')
                .is_some_and(|(label, goal)| !label.trim().is_empty() && !goal.trim().is_empty())
        });
    if flags.harness || (labelled && flags.agents.is_none()) {
        return cmd_wave_spawned(args).await;
    }
    let prompt = flags.positional.join(" ");
    let agents = flags.agents.unwrap_or(2).clamp(1, 64);
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let cwd = cwd(&flags);
    let mut cfg = flags_agent_config(&flags);
    if let Ok(wave_sessions) = open_session_store(&dir) {
        attach_learning(
            &mut cfg,
            &flags,
            &wave_sessions,
            &dir,
            pick_provider_for_review(&flags),
        );
    }
    let tasks: Vec<ChildTask> = (1..=agents)
        .map(|n| ChildTask {
            label: format!("child-{n}"),
            goal: prompt.clone(),
        })
        .collect();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_for_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel_for_signal.cancel();
    });
    let outcomes = run_wave_with(
        provider,
        tools,
        cfg,
        cwd,
        tasks,
        cancel,
        WaveConfig::unbounded(),
    )
    .await;
    signal_task.abort();
    let summary = serde_json::json!({
        "prompt": prompt,
        "agents": agents,
        "outcomes": outcomes.iter().map(|o| serde_json::json!({
            "label": o.label,
            "status": o.status.kind(),
            "summary": o.summary,
            "ok": o.ok(),
        })).collect::<Vec<_>>(),
        "completed": outcomes.iter().filter(|o| o.ok()).count(),
        "failed": outcomes.iter().filter(|o| !o.ok()).count(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).map_err(|e| anyhow::anyhow!("{e}"))?
    );
    Ok(())
}

/// `primecortex rollback [--session ID] [--latest|<checkpoint-id>] [--cwd DIR]`
/// — restore a checkpoint: list with no id + no such session prints
/// them; `--latest` restores the newest; an explicit id restores it.
/// Without `--session`, the most recent session with checkpoints in
/// cwd is used (honest error when there are none).
async fn cmd_rollback(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let cwd = cwd(&flags);
    let store = primecortex_core::CheckpointStore::new(&cwd);
    let session_id = flags
        .session
        .clone()
        .or_else(|| flags.positional.first().filter(|_| !flags.latest).cloned());
    // `--latest` without a session: newest checkpoint across sessions.
    if flags.latest && flags.session.is_none() {
        let root = Path::new(&cwd).join(primecortex_core::CHECKPOINT_ROOT);
        let newest = newest_checkpoint(&store, &root);
        return match newest {
            Some((session, id)) => {
                let m = store
                    .restore(&session, &id)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "rolled back session {session} checkpoint {} ({} entries)",
                    m.id,
                    m.entries.len()
                );
                Ok(())
            }
            None => {
                eprintln!("no checkpoints found under {}", root.display());
                std::process::exit(1);
            }
        };
    }
    let Some(session) = session_id else {
        // List mode.
        let root = Path::new(&cwd).join(primecortex_core::CHECKPOINT_ROOT);
        if !root.is_dir() {
            println!("no checkpoints yet ({} does not exist)", root.display());
            return Ok(());
        }
        let mut printed = false;
        if let Ok(read) = std::fs::read_dir(&root) {
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Ok(list) = store.list(&name) {
                    for m in &list {
                        println!(
                            "{} {} {} entries={}",
                            name,
                            m.id,
                            fmt_ts(m.created_at),
                            m.entries.len()
                        );
                        printed = true;
                    }
                }
            }
        }
        if !printed {
            println!("no checkpoints yet ({} is empty)", root.display());
        }
        return Ok(());
    };
    let id = if flags.latest {
        store
            .latest(&session)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .map(|m| m.id)
            .ok_or_else(|| anyhow::anyhow!("no checkpoints for session {session}"))?
    } else {
        flags
            .positional
            .iter()
            .find(|p| **p != session)
            .cloned()
            .unwrap_or_default()
    };
    if id.is_empty() {
        // `rollback <session>` without id/`--latest` lists that session.
        let list = store.list(&session).map_err(|e| anyhow::anyhow!("{e}"))?;
        if list.is_empty() {
            println!("no checkpoints for session {session}");
        } else {
            for m in &list {
                println!(
                    "{} {} {} entries={}",
                    session,
                    m.id,
                    fmt_ts(m.created_at),
                    m.entries.len()
                );
            }
        }
        return Ok(());
    }
    let m = store
        .restore(&session, &id)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!(
        "rolled back session {session} checkpoint {} ({} entries)",
        m.id,
        m.entries.len()
    );
    Ok(())
}

fn newest_checkpoint(
    store: &primecortex_core::CheckpointStore,
    root: &Path,
) -> Option<(String, String)> {
    let read = std::fs::read_dir(root).ok()?;
    let mut best: Option<(i64, String, String)> = None;
    for entry in read.flatten() {
        let session = entry.file_name().to_string_lossy().into_owned();
        if let Ok(list) = store.list(&session) {
            for m in list {
                let better = match &best {
                    None => true,
                    Some((ts, _, _)) => m.created_at >= *ts,
                };
                if better {
                    best = Some((m.created_at, session.clone(), m.id.clone()));
                }
            }
        }
    }
    best.map(|(_, s, i)| (s, i))
}

/// Production `@url:` fetcher over the SSRF-guarded `web.fetch` path
/// (the same `WebFetchTool` the model calls; loopback only when the
/// tool allows it — default-deny for private targets).
struct WebFetchUrlFetcher;
#[async_trait::async_trait]
impl primecortex_core::UrlFetcher for WebFetchUrlFetcher {
    async fn fetch_text(&self, url: &str) -> primecortex_types::Result<String> {
        let tool = primecortex_tools::builtins::WebFetchTool;
        let ctx = ToolContext {
            cwd: ".".to_owned(),
            session_id: "at-url".to_owned(),
        };
        let out = tool
            .run(
                &ctx,
                serde_json::json!({ "url": url, "timeout_seconds": 20 }),
            )
            .await?;
        if out.is_error {
            return Err(PrimeCortexError::Tool(format!(
                "web.fetch failed: {}",
                out.content
            )));
        }
        Ok(out
            .content
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned())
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
                primecortex_types::ContentPart::ThoughtSignature { .. } => {}
                primecortex_types::ContentPart::Media {
                    mime_type,
                    filename,
                    ..
                } => {
                    text.push_str(&format!(
                        "[attachment: {} ({mime_type})]",
                        filename.as_deref().unwrap_or("file")
                    ));
                }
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
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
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
async fn cmd_wave_spawned(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let profile = profile_or_exit2(&flags);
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
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let bus = primecortex_orchestrate::MessageBus::new();
    let mut cfg = flags_agent_config(&flags);
    if let Ok(wave_sessions) = open_session_store(&dir) {
        attach_learning(
            &mut cfg,
            &flags,
            &wave_sessions,
            &dir,
            pick_provider_for_review(&flags),
        );
    }
    let handle = primecortex_orchestrate::run_wave_spawned(
        provider,
        tools,
        cfg,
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
///   data dir, no systemd). `--daemon-heartbeat` specs are appended to the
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
            if !flags.daemon_heartbeats.is_empty() {
                let mut all = primecortex_orchestrate::load_heartbeats(&paths).unwrap_or_default();
                for spec in &flags.daemon_heartbeats {
                    let hb = primecortex_orchestrate::parse_heartbeat_spec(spec).ok_or_else(|| {
                        anyhow::anyhow!(
                            "daemon start: bad --daemon-heartbeat {spec:?} (expected \"id|prompt|seconds\")"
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
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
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
                "unknown daemon subcommand: {other}\nusage: primecortex daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--daemon-heartbeat \"id|prompt|seconds\"]"
            );
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------
// harness / refine commands (wave 6.5: continual harness + /refine)
// ---------------------------------------------------------------------------

/// Print the unified skill-store + legacy-migration status. Legacy
/// skills are migrated into `<data>/skills` on harness open; anything
/// that could not migrate (name conflicts) is reported here instead
/// of being silently invisible — the legacy files stay on disk.
fn print_skill_store_report(harness: &primecortex_core::HarnessState) {
    let report = harness.skill_store_report();
    println!(
        "skills store: {} (unified; legacy: {})",
        report.unified_dir.display(),
        report.legacy_dir.display()
    );
    if !report.migrated.is_empty() {
        println!(
            "skills store: migrated {} legacy skill(s) on open: {}",
            report.migrated.len(),
            report.migrated.join(", ")
        );
    }
    if !report.legacy_conflicts.is_empty() {
        println!(
            "skills store: {} legacy skill(s) NOT migrated (name exists in unified store; \
             legacy files left in {}): {}",
            report.legacy_conflicts.len(),
            report.legacy_dir.display(),
            report.legacy_conflicts.join(", ")
        );
    }
}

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
            print_skill_store_report(&harness);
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
            if kind == primecortex_core::ComponentKind::Skills {
                print_skill_store_report(&harness);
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

/// Real held-out gate scorer for `refine --apply`: runs the
/// primecortex-eval builtin scenarios through the configured
/// provider (same provider family as the reflector turn) against
/// the baseline and candidate system prompts and averages
/// `Scenario::score`. With `--fake` the provider ignores prompts,
/// so baseline == candidate — the CLI labels that state honestly
/// as a weak gate instead of dressing it up as a real pass.
struct EvalGateScorer {
    provider: Arc<dyn Provider>,
    scenarios: Vec<Scenario>,
    cwd: String,
}

#[async_trait::async_trait]
impl primecortex_core::RefineScorer for EvalGateScorer {
    async fn score(
        &self,
        harness: &primecortex_core::HarnessState,
        edit: Option<&primecortex_core::ProposedEdit>,
    ) -> f32 {
        if self.scenarios.is_empty() {
            return 0.0;
        }
        let system = primecortex_core::refine::gate_candidate_system_prompt(harness, edit);
        let agent = Agent::new(
            self.provider.clone(),
            Arc::new(ToolRegistry::new()),
            AgentConfig {
                system,
                ..AgentConfig::default()
            },
        );
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: "refine-gate".to_owned(),
        };
        let mut total = 0.0f32;
        for scenario in &self.scenarios {
            let mut history: Vec<Message> = Vec::new();
            match agent
                .run_turn(&mut history, scenario.prompt.clone(), &ctx)
                .await
            {
                Ok(outcome) => {
                    total += scenario.score(&history, &outcome.text, &outcome.tools_run);
                }
                Err(_) => {
                    // A failed scenario turn scores 0 — the gate
                    // fails closed instead of skipping evidence.
                }
            }
        }
        total / self.scenarios.len() as f32
    }
}

/// `primecortex refine [--focus TEXT] [--apply]` — two-phase harness refinement.
///
/// **Plan** runs one reflector turn over a snapshot of the current
/// harness (proposes the smallest relevant edit, applies nothing).
/// **Default is plan-only**: exit 0 after printing the proposal.
/// Pass `--apply` to run the held-out gate (real eval scenarios over
/// the configured provider; baseline vs candidate) and apply exactly
/// the proposed edit through the audited harness CRUD (trigger
/// `refine:apply`) — a gate reject is audited without ever writing
/// the edit. Without a parseable proposal the command exits 1
/// honestly (nothing applied).
async fn cmd_refine(args: &[String]) -> anyhow::Result<()> {
    // `--no-gate` / `--apply` are scoped to this command (scanned
    // here, not via the shared Flags parser): `--apply` is the
    // explicit opt-in to mutation; without it the command is
    // plan-only. The env opt-out PRIMECORTEX_REFINE_GATE=0 is
    // honoured by core as well and also requires --apply to write.
    let no_gate = args.iter().any(|a| a == "--no-gate");
    let apply = args.iter().any(|a| a == "--apply");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| *a != "--no-gate" && *a != "--apply")
        .cloned()
        .collect();
    let flags = parse_flags(&filtered)?;
    let dir = data_dir(&flags);
    let harness = primecortex_core::HarnessState::open(&dir)
        .map_err(|e| anyhow::anyhow!("refine: open harness: {e}"))?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let gate_is_fake = provider.slug() == "fake";
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let agent = primecortex_core::reflector_agent(provider.clone(), tools);
    let cwd = cwd(&flags);
    let ctx = primecortex_tools::ToolContext {
        cwd: cwd.clone(),
        session_id: "refine".to_owned(),
    };
    let mut history: Vec<primecortex_types::Message> = Vec::new();
    let mut refiner = primecortex_core::Refiner::new();
    if no_gate {
        refiner.set_gate_enabled(false);
        println!("[refine:gate] held-out gate disabled (--no-gate)");
    } else {
        // Real gate: eval scenarios over the configured provider.
        // No constant 1.0 — baseline and candidate each run the
        // scenarios for real; with a fake provider the comparison
        // is prompt-insensitive (labelled below, honestly weak).
        refiner = refiner.with_gate_scorer(Arc::new(EvalGateScorer {
            provider: provider.clone(),
            scenarios: Scenario::builtin(),
            cwd: cwd.clone(),
        }));
    }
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
        .plan(&agent, &harness, &mut history, &ctx, focusarg.as_deref())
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
    if !apply {
        // Plan-only is the default: mutation requires the explicit
        // --apply opt-in. Nothing was written (audit stays clean).
        println!(
            "[refine] plan-only (default): pass --apply to run the held-out gate and apply this edit"
        );
        return Ok(());
    }
    let applied = refiner
        .apply_pending(&harness)
        .await
        .map_err(|e| anyhow::anyhow!("refine apply: {e}"))?;
    if let Some(verdict) = &applied.gate {
        println!(
            "[refine:gate] {} baseline {:.2} candidate {:.2} epsilon {:.2}",
            if verdict.accepted {
                "passed"
            } else {
                "REJECTED"
            },
            verdict.baseline,
            verdict.candidate,
            verdict.epsilon
        );
        if gate_is_fake {
            // A fake-provider pass must never look like a real pass:
            // the fake ignores the prompt, so this verdict proves
            // nothing about the edit's semantic effect.
            println!("[refine:gate] weak gate (fake provider — semantic edits not verifiable)");
        }
    }
    println!(
        "[refine:apply] {} (audit: {})",
        applied.detail,
        applied.audit_id.as_deref().unwrap_or("(none)")
    );
    if !applied.applied {
        // Gate reject: a proposal existed but was refused — exit 1
        // honestly (net harness state unchanged, reject audited).
        std::process::exit(1);
    }
    Ok(())
}

/// Parsed `--pilot*` flags for `eval bench --pilot` (peeled in
/// [`cmd_eval_bench`], like the existing bench flags).
struct PilotCliOpts {
    tasks: usize,
    seeds: usize,
    budget_tokens: u64,
    out: PathBuf,
    /// `--pilot-keep` (pc24): run only the hidden tasks the
    /// screening report kept, instead of the `--pilot-tasks`
    /// round-robin selection.
    keep: bool,
    /// `--pilot-keep-report PATH`: screening report to read the
    /// keep list from. `None` = `./screen-report.json` in the cwd.
    keep_report: Option<PathBuf>,
    /// `--pilot-trace` (pc26): run only the contrast arms
    /// `off`/`frozen`/`trace` (trace-retrieval arm: one top-1
    /// verified-episode excerpt lesson per task family, collected
    /// in memory during the train phase) instead of the default
    /// `off`/`placebo`/`frozen` arms. Implies `--pilot`.
    trace: bool,
    /// `--pilot-oracle` (pc26): additionally run the `oracle` arm
    /// (one hand-written family lesson per task) next to the
    /// selected arms. Implies `--pilot`.
    oracle: bool,
}

/// Report path derived from the records path: `pilot-report.json`
/// next to `--pilot-out` (default: `./pilot-report.json`).
fn pilot_report_path_for(out: &Path) -> PathBuf {
    match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("pilot-report.json"),
        _ => PathBuf::from("pilot-report.json"),
    }
}

/// Screening report `--pilot-keep` reads: the explicit
/// `--pilot-keep-report` path, else `./screen-report.json` in the
/// cwd (pc24 spec; note `--screen` writes its report next to
/// `--pilot-out`, so a non-default `--pilot-out` needs the
/// explicit flag to point at it).
fn pilot_keep_report_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from("screen-report.json"),
    }
}

/// Kept task ids from a parsed screening report (`ScreenReport`
/// JSON: `tasks[]` with string `id` and boolean `keep`), in
/// report order. Malformed shapes are honest errors naming the
/// offending entry — a keep list is never guessed.
fn pilot_keep_ids_from_report(value: &serde_json::Value) -> Result<Vec<String>, String> {
    let tasks = value["tasks"]
        .as_array()
        .ok_or_else(|| "missing `tasks` array".to_owned())?;
    let mut ids = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        let id = task["id"]
            .as_str()
            .ok_or_else(|| format!("tasks[{i}] has no string `id`"))?;
        let keep = task["keep"]
            .as_bool()
            .ok_or_else(|| format!("tasks[{i}] ({id}) has no boolean `keep`"))?;
        if keep {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

/// Enumerate every lesson in a train store. The memory API has no
/// "all lessons" getter (`lessons_for_scope` filters by scope glob),
/// so probe with every bank file path, every bank parent directory,
/// and root probes for every bank extension (plus common ones):
/// agent-written lesson scopes are `""`, `*.ext`, or `<dir>/**`
/// from touched paths, all of which these probes cover for bank
/// tasks. The caller verifies completeness by comparing
/// [`primecortex_memory::lessons::lesson_store_snapshot_hash`] of
/// the result against the store's own snapshot hash.
fn pilot_all_lessons(store: &primecortex_memory::MemoryStore) -> Vec<primecortex_memory::Lesson> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut probes: BTreeSet<String> = BTreeSet::new();
    let mut exts: BTreeSet<String> = [
        "rs", "txt", "md", "toml", "json", "sql", "yaml", "yml", "py", "sh", "csv",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    for task in primecortex_eval::builtin_taskbank() {
        for file in primecortex_eval::seed_files(&task)
            .into_iter()
            .chain(primecortex_eval::solution_files(&task))
            .chain(primecortex_eval::naive_files(&task))
        {
            probes.insert(file.path.clone());
            if let Some((_, ext)) = file.path.rsplit_once('.')
                && !ext.is_empty()
                && !ext.contains('/')
            {
                exts.insert(ext.to_owned());
            }
            let segs: Vec<&str> = file.path.split('/').collect();
            for i in 1..segs.len() {
                let dir = segs[..i].join("/");
                probes.insert(format!("{dir}/pilot-probe.rs"));
                probes.insert(format!("{dir}/pilot-probe.txt"));
                probes.insert(format!("{dir}/pilot-probe"));
            }
        }
    }
    for ext in &exts {
        probes.insert(format!("pilot-probe.{ext}"));
    }
    probes.insert("pilot-probe".to_owned());
    let mut by_id: BTreeMap<String, primecortex_memory::Lesson> = BTreeMap::new();
    for probe in &probes {
        if let Ok(lessons) = store.lessons_for_scope(probe) {
            for lesson in lessons {
                by_id.entry(lesson.id.clone()).or_insert(lesson);
            }
        }
    }
    by_id.into_values().collect()
}

/// `primecortex eval bench --pilot` — live paired learning-proof
/// entry (pc20; `docs/PROOF-DESIGN.md` pilot, pc19 runner).
///
/// Train phase: for every selected test-task family, all train-split
/// bank instances run once through the agent (same provider as the
/// test phase) in ReadWrite mode against a per-family train store;
/// the lessons those runs wrote are then frozen (snapshot hash
/// logged). Every train workspace is scored with the bank scorer
/// before deletion, and episodes / verified (scorer pass) /
/// agent_verified (clean finish with executed tools) /
/// lessons_written are reported separately, total and per family
/// (`train_episodes`/`train_verified`/`train_agent_verified`/
/// `train_lessons_written`/`train_families`), so a family with 0
/// lessons reads as what it is instead of an opaque zero. A family
/// outside the test selection is trained the same way to supply
/// the placebo arm's foreign lessons (honest placeholder when that
/// yields none, or no foreign family exists).
/// Test phase: [`primecortex_eval::suite::run_pilot_paired_budgeted`]
/// with arms off/placebo/frozen, fresh data dir + workspace per
/// `(arm, task, seed)` inside the runner.
///
/// Budget: `--pilot-budget-tokens` is a hard cap on the summed
/// provider-reported prompt+completion tokens over train + test;
/// checked after every train run and every test run. Exceeding it
/// stops the pilot, writes records-so-far plus the report with
/// `budget_exceeded: true`, and exits 2. `0` = unlimited, with a
/// warning. Exit 0 only when the report was written without a
/// budget abort.
///
/// `--pilot-keep [--pilot-keep-report PATH]` (pc24): instead of
/// the `--pilot-tasks` round-robin, run exactly the hidden tasks
/// the screening report kept (default `./screen-report.json`).
/// The keep list is resolved before any provider is built; a
/// missing/malformed report (or one keeping 0 tasks) is an
/// honest error exit before anything runs. Placebo lessons are
/// seeded forced + token-matched to the frozen pool (pc24), so
/// the placebo arm really injects foreign lessons.
///
/// `--pilot-trace [--pilot-oracle]` (pc26, Opus R5 #1 trace-
/// retrieval contrast): the test phase runs only
/// `off`/`frozen`/`trace` (+ `oracle` with `--pilot-oracle`) on
/// the same seeds — Distilled vs Trace-Excerpt vs Oracle through
/// the same injection pipeline. During the train phase the CLI
/// additionally keeps, in memory only, each episode's turn
/// history excerpt (action/command lines of the best verified —
/// scorer-passed, fewest steps — train episode per selected
/// family, ≤600 chars; no new schema, no persisted traces) and
/// seeds exactly that one excerpt lesson per test task. A family
/// without a verified train episode gets the honest empty trace
/// arm (record/report notes say so). The foreign placebo train
/// family is skipped in trace mode (the placebo arm does not
/// run, so its budget is not spent); budget-cap logic is
/// otherwise unchanged. Pilot seeding caps frozen/placebo lessons
/// at 2 per scope (suite guardrail `k <= 2`).
///
/// Stall/keepalive/verify/shared-target (PROOF-DESIGN §6): stall
/// shadow is enforced through the existing env wiring
/// (`PRIMECORTEX_STALL_MODE=shadow` is set in this process before
/// any agent is built, so `Agent::new` picks shadow mode). The
/// keepalive/verify-filter/shared-target switches are NOT unset in
/// the subprocess env by the pilot; their env bits at pilot start
/// are recorded as report notes (keepalive/verify ride in every
/// record's `config_hash`; shared-target does not, so that bit is
/// note-only and a set shared target invalidates isolation).
#[allow(clippy::too_many_lines)]
async fn cmd_eval_bench_pilot(
    flags: Flags,
    profile_name: &str,
    json: bool,
    pilot: PilotCliOpts,
) -> anyhow::Result<()> {
    use primecortex_eval::suite::{
        PilotArm, PilotOpts, TraceLessonsByFamily, run_pilot_paired_budgeted_with_trace,
    };
    use primecortex_memory::lessons::{LessonStoreMode, lesson_store_snapshot_hash};
    use std::time::{SystemTime, UNIX_EPOCH};

    // --pilot-keep (pc24): resolve the screening keep list FIRST,
    // before any provider is built or run starts, so a missing or
    // malformed report fails honestly and cheaply instead of
    // after a train phase. Default path: ./screen-report.json.
    let mut keep_ids: Vec<String> = Vec::new();
    let mut keep_report_used: Option<PathBuf> = None;
    if pilot.keep {
        let path = pilot_keep_report_path(pilot.keep_report.as_deref());
        if !path.exists() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: screening report not found at {} — run \
                 `eval bench --pilot --screen` first (it writes \
                 screen-report.json next to --pilot-out) or pass \
                 --pilot-keep-report PATH",
                path.display()
            ));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: cannot read screening report {}: {e}",
                path.display()
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: screening report {} is not valid JSON: {e}",
                path.display()
            )
        })?;
        keep_ids = pilot_keep_ids_from_report(&value).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: invalid screening report {}: {e}",
                path.display()
            )
        })?;
        if keep_ids.is_empty() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: screening report {} keeps 0 tasks — nothing \
                 to run (re-run --screen; kept tasks need off <= 2/3 and \
                 a full oracle pass)",
                path.display()
            ));
        }
        keep_report_used = Some(path);
    }

    // Stall shadow first (existing env wiring, see fn docs).
    let stall_env_before = std::env::var("PRIMECORTEX_STALL_MODE").ok();
    // SAFETY: this runs at pilot-command start, before any agent or
    // worker thread is spawned in this dedicated process; no other
    // thread reads the environment concurrently with this write.
    unsafe {
        std::env::set_var("PRIMECORTEX_STALL_MODE", "shadow");
    }

    let mut notes: Vec<String> = vec![format!(
        "pilot: stall shadow enforced via PRIMECORTEX_STALL_MODE=shadow \
         (env before pilot: {})",
        stall_env_before.as_deref().unwrap_or("<unset>")
    )];
    if pilot.budget_tokens == 0 {
        eprintln!(
            "warning: eval bench --pilot runs with --pilot-budget-tokens=0 (unlimited): \
             no hard token cap — a live pilot can spend unbounded tokens"
        );
        notes.push(
            "budget: --pilot-budget-tokens=0 (unlimited, no hard cap) — WARNING: \
             no budget protection on this pilot run"
                .to_owned(),
        );
    }
    let keepalive_env = std::env::var("PRIMECORTEX_CACHE_KEEPALIVE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let verify_env = std::env::var("PRIMECORTEX_VERIFY_FILTER")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let shared_env = env_nonempty("PRIMECORTEX_SHARED_CARGO_TARGET")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    notes.push(format!(
        "pilot config env notes: keepalive_enabled_env={keepalive_env} \
         verify_filter_enabled_env={verify_env} shared_cargo_target_env={shared_env}; \
         pilot does NOT unset these env switches — keepalive/verify bits ride in \
         every record's config_hash, shared-target does not (note-only; a set \
         shared target breaks per-run target isolation)"
    ));

    // Provider: --fake stays fake; otherwise the existing
    // pick_provider path builds the live provider for the flags role.
    let provider: Arc<dyn Provider> = if flags.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();
    let model_label = provider.default_model().to_owned();
    notes.push(format!(
        "pilot provider: slug={provider_label} model={model_label} fake={}",
        flags.fake
    ));

    let mut cfg = flags_agent_config(&flags);
    if let Some(parsed) = primecortex_tools::HarnessProfile::parse(profile_name) {
        cfg.profile = parsed;
    }
    cfg.checkpoints = false;
    let tools = registry();

    // Test-task selection: round-robin over families (first test
    // instance per family first), deterministic in bank order —
    // or, with --pilot-keep (pc24), exactly the hidden variants
    // the screening report kept (report order; ids that resolve
    // to no hidden test task are noted and skipped, and
    // `--pilot-tasks` is ignored in keep mode).
    let bank = primecortex_eval::builtin_taskbank();
    let mut test_bank: Vec<primecortex_eval::TaskBankTask> = Vec::new();
    if pilot.keep {
        notes.push(format!(
            "pilot-keep: {} kept task id(s) from {}; --pilot-tasks={} \
             ignored in keep mode (the screening report is authoritative)",
            keep_ids.len(),
            keep_report_used
                .as_ref()
                .map_or("<none>".to_owned(), |p| p.display().to_string()),
            pilot.tasks
        ));
        let mut unknown: Vec<String> = Vec::new();
        for id in &keep_ids {
            let found = bank
                .iter()
                .filter(|t| t.split == primecortex_eval::TaskSplit::Test)
                .find_map(|t| {
                    let hidden = t.hidden_variant();
                    (hidden.id == *id).then_some(hidden)
                });
            match found {
                Some(task) => test_bank.push(task),
                None => unknown.push(id.clone()),
            }
        }
        if !unknown.is_empty() {
            notes.push(format!(
                "pilot-keep: {} report id(s) resolve to no hidden test \
                 task, skipped: {}",
                unknown.len(),
                unknown.join(",")
            ));
        }
        if test_bank.is_empty() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: none of the {} kept id(s) in {} resolve to \
                 hidden test tasks — nothing to run",
                keep_ids.len(),
                keep_report_used
                    .as_ref()
                    .map_or("<none>".to_owned(), |p| p.display().to_string())
            ));
        }
    } else {
        let mut round = 0usize;
        while test_bank.len() < pilot.tasks {
            let mut progressed = false;
            for family in primecortex_eval::TaskFamily::all() {
                let fam_tests: Vec<&primecortex_eval::TaskBankTask> = bank
                    .iter()
                    .filter(|t| t.family == family && t.split == primecortex_eval::TaskSplit::Test)
                    .collect();
                if let Some(task) = fam_tests.get(round)
                    && test_bank.len() < pilot.tasks
                {
                    test_bank.push((*task).clone());
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
            round += 1;
        }
        if test_bank.len() < pilot.tasks {
            notes.push(format!(
                "pilot: requested {} test tasks, bank test split provides only {} (capped)",
                pilot.tasks,
                test_bank.len()
            ));
        }
    }
    let mut selected_families: Vec<primecortex_eval::TaskFamily> = Vec::new();
    for task in &test_bank {
        if !selected_families.contains(&task.family) {
            selected_families.push(task.family);
        }
    }
    // One foreign family trains purely for the placebo arm.
    // pc26: in trace mode the placebo arm does not run, so the
    // foreign train family is skipped entirely (its tokens would
    // be spent for nothing; the budget cap logic itself is
    // unchanged). The placebo notes below disclose the skip.
    let placebo_family = if pilot.trace {
        None
    } else {
        primecortex_eval::TaskFamily::all()
            .into_iter()
            .find(|f| !selected_families.contains(f))
    };
    let mut train_families = selected_families.clone();
    if let Some(family) = placebo_family {
        train_families.push(family);
    }

    // ---- Train phase (ReadWrite, per-family store, frozen after) ----
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let train_root = std::env::temp_dir().join(format!(
        "pc-eval-pilot-train-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&train_root)?;

    let mut budget_used: u64 = 0;
    let mut budget_exceeded = false;
    let mut train_runs = 0usize;
    // Report honesty (pc25): episodes / verified / lessons written
    // are counted separately (total + per family) so a `lessons=0`
    // family is readable: `verified` = bank-scorer pass on the
    // post-turn workspace, `agent_verified` = clean finish with
    // executed tools (the core verified-success shape), lessons =
    // enumerated store rows at freeze time.
    let mut train_verified = 0usize;
    let mut train_agent_verified = 0usize;
    let mut train_lessons_written = 0usize;
    let mut train_family_reports: Vec<serde_json::Value> = Vec::new();
    let mut frozen_lessons: Vec<primecortex_memory::Lesson> = Vec::new();
    let mut placebo_lessons: Vec<primecortex_memory::Lesson> = Vec::new();
    // pc26 trace arm: in-memory excerpt candidates per episode
    // (selected families only are consumed below). Deliberately
    // process-local: the train histories already exist here, so
    // no SessionStore schema is read or added and nothing about
    // episode traces is persisted beyond this pilot run.
    let mut trace_candidates: Vec<primecortex_eval::suite::TrainEpisodeExcerpt> = Vec::new();

    for family in &train_families {
        let fam_dir = train_root.join(family.as_str());
        std::fs::create_dir_all(&fam_dir)?;
        let memory = primecortex_memory::MemoryStore::open(fam_dir.join("memory.db"))
            .map_err(|e| anyhow::anyhow!("pilot train[{family:?}]: open memory store: {e}"))?;
        let memory_store = Arc::new(std::sync::Mutex::new(memory));
        let session_store = Arc::new(
            SessionStore::open(fam_dir.join("sessions.db"))
                .map_err(|e| anyhow::anyhow!("pilot train[{family:?}]: open session store: {e}"))?,
        );
        let train_instances: Vec<primecortex_eval::TaskBankTask> = bank
            .iter()
            .filter(|t| t.family == *family && t.split == primecortex_eval::TaskSplit::Train)
            .cloned()
            .collect();
        let mut fam_episodes = 0usize;
        let mut fam_verified = 0usize;
        let mut fam_agent_verified = 0usize;
        for task in &train_instances {
            let root = fam_dir.join(format!("ws-{}", task.id));
            primecortex_eval::build_seed_workspace(task, &root)
                .map_err(|e| anyhow::anyhow!("pilot train: seed {}: {e}", task.id))?;
            let session_id = format!("pilot-train-{}-{}", family.as_str(), task.id);
            let recorder = Arc::new(primecortex_eval::TraceRecorder::new(
                session_id.clone(),
                0,
                provider.default_model().to_owned(),
            ));
            let mut train_cfg = cfg.clone();
            train_cfg.checkpoints = false;
            train_cfg.lesson_store_mode = LessonStoreMode::ReadWrite;
            train_cfg.profile_store = Some(Arc::clone(&memory_store));
            train_cfg.reflections = Some(Arc::clone(&session_store));
            let agent = Agent::new(Arc::clone(&provider), Arc::clone(&tools), train_cfg)
                .with_observer(recorder.clone());
            let ctx = ToolContext {
                cwd: root.to_string_lossy().into_owned(),
                session_id: session_id.clone(),
            };
            let mut history: Vec<Message> = Vec::new();
            let outcome = agent
                .run_turn(&mut history, task.prompt.clone(), &ctx)
                .await;
            // Report honesty (pc25): score the post-turn workspace
            // BEFORE it is deleted below. A cheap clean episode can
            // be verified on both axes yet write no lesson (the pc12
            // costly gate needs a costly signal) — the split counts
            // make a `lessons=0` family readable instead of opaque.
            let verdict = primecortex_eval::score_task(task, &root);
            if verdict.passed {
                fam_verified += 1;
            }
            if outcome
                .as_ref()
                .is_ok_and(|o| o.finished_cleanly && !o.tools_run.is_empty())
            {
                fam_agent_verified += 1;
            }
            let traces = recorder.finish();
            // pc26 trace arm: harvest this episode's action/command
            // excerpt NOW, while history + workspace root are alive
            // (the workspace is deleted below; the excerpt itself is
            // kept in memory only). `verified` for the trace arm is
            // the bank-scorer pass above; steps = trace records,
            // falling back to executed tool calls when none exist.
            if pilot.trace {
                let episode_excerpt = primecortex_eval::suite::episode_excerpt(&history, &root);
                let episode_steps = if traces.is_empty() {
                    outcome.as_ref().map_or(0, |o| o.tools_run.len())
                } else {
                    traces.len()
                };
                trace_candidates.push(primecortex_eval::suite::TrainEpisodeExcerpt {
                    family: family.as_str().to_owned(),
                    task_id: task.id.clone(),
                    source_session: session_id.clone(),
                    steps: episode_steps,
                    passed: verdict.passed,
                    excerpt: episode_excerpt.text,
                    scope_glob: episode_excerpt.scope_glob,
                });
            }
            let used: u64 = traces.iter().fold(0u64, |acc, t| {
                acc.saturating_add(t.input_tokens.unwrap_or(0))
                    .saturating_add(t.output_tokens.unwrap_or(0))
            });
            budget_used = budget_used.saturating_add(used);
            train_runs += 1;
            fam_episodes += 1;
            let _ = std::fs::remove_dir_all(&root);
            if pilot.budget_tokens > 0 && budget_used > pilot.budget_tokens {
                budget_exceeded = true;
                notes.push(format!(
                    "budget_exceeded during train phase: cumulative prompt+completion \
                     tokens {budget_used} exceeded cap {} after train run {train_runs} \
                     ({}); pilot stopped before the test phase",
                    pilot.budget_tokens, task.id
                ));
                break;
            }
        }
        // Freeze this family's store (partial when the budget broke
        // mid-family: lessons written so far, hash says so honestly).
        let (fam_lessons, fam_hash, fam_complete) = {
            let guard = memory_store
                .lock()
                .map_err(|_| anyhow::anyhow!("pilot train store lock poisoned"))?;
            let lessons = pilot_all_lessons(&guard);
            let store_hash = guard
                .lesson_store_snapshot_hash()
                .map_err(|e| anyhow::anyhow!("pilot train: snapshot hash: {e}"))?;
            let complete = lesson_store_snapshot_hash(&lessons) == store_hash;
            (lessons, store_hash, complete)
        };
        notes.push(format!(
            "train[{}]: instances={} episodes={fam_episodes} verified={fam_verified} \
             agent_verified={fam_agent_verified} lessons={} snapshot_hash={} \
             enumeration_complete={fam_complete}",
            family.as_str(),
            train_instances.len(),
            fam_lessons.len(),
            fam_hash
        ));
        train_verified += fam_verified;
        train_agent_verified += fam_agent_verified;
        train_lessons_written += fam_lessons.len();
        train_family_reports.push(serde_json::json!({
            "family": family.as_str(),
            "instances": train_instances.len(),
            "episodes": fam_episodes,
            "verified": fam_verified,
            "agent_verified": fam_agent_verified,
            "lessons_written": fam_lessons.len(),
            "snapshot_hash": fam_hash,
            "enumeration_complete": fam_complete,
        }));
        if !fam_complete {
            notes.push(format!(
                "train[{}]: WARNING scope-probe enumeration did not reproduce the \
                 store snapshot hash; the frozen lesson set may be incomplete",
                family.as_str()
            ));
        }
        if selected_families.contains(family) {
            frozen_lessons.extend(fam_lessons);
        } else {
            placebo_lessons = fam_lessons;
        }
        if budget_exceeded {
            break;
        }
    }
    // ---- pc26 trace excerpts: top-1 verified episode per family ----
    // Selected (test) families only; the foreign placebo family
    // never contributes a trace lesson. A family whose train phase
    // produced no scorer-passed episode (or only empty excerpts)
    // seeds nothing — the trace arm then runs honestly empty for
    // its tasks and the per-family note below says so.
    let mut trace_lessons_by_family = TraceLessonsByFamily::new();
    let mut trace_family_reports: Vec<serde_json::Value> = Vec::new();
    for family in &selected_families {
        let fam_candidates: Vec<primecortex_eval::suite::TrainEpisodeExcerpt> = trace_candidates
            .iter()
            .filter(|c| c.family == family.as_str())
            .cloned()
            .collect();
        let verified_episodes = fam_candidates.iter().filter(|c| c.passed).count();
        let best = primecortex_eval::suite::best_verified_train_excerpt(&fam_candidates);
        let (seeded, best_task, best_steps, excerpt_chars, excerpt_scope) = match &best {
            Some(episode) => {
                match primecortex_eval::suite::trace_lesson_from_train_excerpt(episode) {
                    Some(lesson) => {
                        let chars = lesson.text.chars().count();
                        let scope = lesson.scope_glob.clone();
                        trace_lessons_by_family.insert(family.as_str().to_owned(), lesson);
                        (
                            true,
                            Some(episode.task_id.clone()),
                            Some(episode.steps),
                            chars,
                            scope,
                        )
                    }
                    None => (
                        false,
                        Some(episode.task_id.clone()),
                        Some(episode.steps),
                        0,
                        episode.scope_glob.clone(),
                    ),
                }
            }
            None => (false, None, None, 0, String::new()),
        };
        trace_family_reports.push(serde_json::json!({
            "family": family.as_str(),
            "episodes": fam_candidates.len(),
            "verified_episodes": verified_episodes,
            "seeded": seeded,
            "best_task": best_task,
            "best_steps": best_steps,
            "excerpt_chars": excerpt_chars,
            "scope_glob": excerpt_scope,
        }));
        notes.push(format!(
            "trace[{}]: episodes={} verified={verified_episodes} seeded={seeded} \
             best_task={} best_steps={} excerpt_chars={excerpt_chars} \
             scope={excerpt_scope:?} (top-1 verified episode excerpt, \
             in-memory only — no persisted traces)",
            family.as_str(),
            fam_candidates.len(),
            best_task.as_deref().unwrap_or("<none>"),
            best_steps.map_or_else(|| "<none>".to_owned(), |s| s.to_string())
        ));
    }
    if pilot.trace {
        notes.push(format!(
            "trace arm (pc26): {} excerpt lesson(s) for selected familie(s) [{}]; \
             exactly 1 seeded per test task of that family (read-only, \
             force=false, task_start, train scope); pilot seeding caps \
             frozen/placebo at {} per scope (k<=2 guardrail); trace lessons \
             are probation lessons — injection follows the agent probation \
             gate (~half of sessions), the records' included counts are \
             the evidence",
            trace_lessons_by_family.len(),
            trace_lessons_by_family
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(","),
            primecortex_eval::suite::PILOT_SEED_PER_SCOPE_CAP
        ));
    }

    // pc24: the placebo arm seeds forced + token-matched lessons
    // (the runner re-applies the same matching at seeding time;
    // applying it here too keeps the CLI report counts/chars the
    // matched ones). Source family selection is unchanged: the
    // first family outside the test selection, trained above.
    let placebo_raw_chars: usize = placebo_lessons.iter().map(|l| l.text.chars().count()).sum();
    let frozen_chars: usize = frozen_lessons.iter().map(|l| l.text.chars().count()).sum();
    placebo_lessons =
        primecortex_eval::suite::token_matched_placebo_lessons(&placebo_lessons, &frozen_lessons);
    let placebo_matched_chars: usize = placebo_lessons.iter().map(|l| l.text.chars().count()).sum();
    notes.push(format!(
        "placebo force (pc24): token-matched {} foreign lesson(s) from {:?} \
         to the frozen pool (placebo_chars {placebo_raw_chars} -> \
         {placebo_matched_chars}, frozen_chars {frozen_chars}, \
         frozen_lessons {}); seeded with force=true — scope+probation \
         gates bypassed, budget/stale/trigger still apply",
        placebo_lessons.len(),
        placebo_family,
        frozen_lessons.len()
    ));
    let train_tokens_used = budget_used;
    let train_snapshot_hash = lesson_store_snapshot_hash(&frozen_lessons);
    notes.push(format!(
        "train frozen (pooled over selected families {}): frozen_lessons={} \
         placebo_lessons={} placebo_source_family={} train_snapshot_hash={}",
        selected_families
            .iter()
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join(","),
        frozen_lessons.len(),
        placebo_lessons.len(),
        placebo_family.map_or("<none>".to_owned(), |f| f.as_str().to_owned()),
        train_snapshot_hash
    ));
    if pilot.trace {
        notes.push(
            "placebo: skipped in --pilot-trace mode (placebo arm not run; \
             no foreign train family trained)"
                .to_owned(),
        );
    } else if placebo_family.is_none() {
        notes.push(
            "placebo: no foreign family available in the bank (every family is a \
             test family) — placebo arm is the honest placeholder"
                .to_owned(),
        );
    } else if let Some(family) = placebo_family
        && placebo_lessons.is_empty()
    {
        notes.push(format!(
            "placebo: source family {} train phase wrote 0 lessons — placebo arm \
             is the honest placeholder (byte-identical to off, flagged in report)",
            family.as_str()
        ));
    }
    notes.push(
        "placebo limitation: run_pilot_paired takes one pooled placebo_lessons \
         set (not per-task rotated); the source above is foreign to every \
         selected test task. Since pc24 those lessons are seeded force=true \
         + token-matched to the frozen pool: the scope and probation gates \
         are bypassed, but budget, the stale-scope check and the trigger \
         filter still decide injection — a foreign lesson whose literal \
         scope directory is absent in a test workspace stays stale-blocked \
         (visible in the force-placebo eligible/included numbers)"
            .to_owned(),
    );

    // ---- Test phase (paired, budget-checked after every run) ----
    // pc26 arm selection: --pilot-trace runs ONLY off+frozen+trace
    // (+oracle with --pilot-oracle) on the same seeds; --pilot-oracle
    // alone adds oracle to the default three arms; otherwise the
    // default off/placebo/frozen set is unchanged.
    let pilot_arms: Vec<PilotArm> = if pilot.trace {
        let mut arms = vec![PilotArm::Off, PilotArm::Frozen, PilotArm::Trace];
        if pilot.oracle {
            arms.push(PilotArm::Oracle);
        }
        arms
    } else if pilot.oracle {
        vec![
            PilotArm::Off,
            PilotArm::Placebo,
            PilotArm::Frozen,
            PilotArm::Oracle,
        ]
    } else {
        PilotArm::all().to_vec()
    };
    let suite_tasks: Vec<primecortex_eval::SuiteTask> =
        test_bank.iter().map(|t| t.to_suite_task()).collect();
    let seeds_vec: Vec<u64> = (1..=u64::try_from(pilot.seeds).unwrap_or(0)).collect();
    let mut pilot_report: Option<primecortex_eval::suite::PilotReport> = None;
    if !budget_exceeded {
        let factory_provider = Arc::clone(&provider);
        let make_provider =
            move |_task: &primecortex_eval::SuiteTask, _arm: PilotArm, _seed: u64| {
                Arc::clone(&factory_provider)
            };
        let opts = PilotOpts {
            arms: pilot_arms.clone(),
            seeds: seeds_vec.clone(),
            order_seed: 42,
            bootstrap_resamples: 1000,
            bootstrap_seed: 42,
            provider_label: provider_label.clone(),
            frozen_lessons: frozen_lessons.clone(),
            placebo_lessons: placebo_lessons.clone(),
        };
        let (report, outcome) = run_pilot_paired_budgeted_with_trace(
            &suite_tasks,
            &opts,
            &trace_lessons_by_family,
            Arc::clone(&tools),
            cfg.clone(),
            make_provider,
            pilot.budget_tokens,
            budget_used,
        )
        .await;
        budget_used = outcome.budget_used;
        budget_exceeded = outcome.budget_exceeded;
        pilot_report = Some(report);
    }

    // ---- Report + records (always written, also on budget abort) ----
    let (records_json, deltas_list, leading_list, base_notes, placebo_placeholder) =
        match &pilot_report {
            Some(report) => {
                let value = report.to_json();
                (
                    value["records"].clone(),
                    value["deltas"].clone(),
                    value["leading_indicators"].clone(),
                    report.notes.clone(),
                    report.placebo_placeholder,
                )
            }
            None => (
                serde_json::json!([]),
                serde_json::json!([]),
                serde_json::json!([]),
                Vec::new(),
                placebo_lessons.is_empty(),
            ),
        };
    if let Some(report) = &pilot_report
        && report
            .records
            .iter()
            .any(|r| r.prompt_tokens.is_none() || r.completion_tokens.is_none())
    {
        notes.push(
            "budget accounting: some records reported no prompt/completion tokens \
             (None counts as 0) — a provider that reports no tokens cannot be \
             budget-capped"
                .to_owned(),
        );
    }
    notes.extend(base_notes);
    let delta_for = |arm: &str| -> serde_json::Value {
        deltas_list
            .as_array()
            .and_then(|arr| arr.iter().find(|d| d["arm"] == arm).cloned())
            .unwrap_or(serde_json::Value::Null)
    };
    let leading_for = |arm: &str| -> serde_json::Value {
        leading_list
            .as_array()
            .and_then(|arr| arr.iter().find(|l| l["arm"] == arm).cloned())
            .unwrap_or(serde_json::Value::Null)
    };
    let records_count = records_json.as_array().map_or(0, Vec::len);
    let report_json = serde_json::json!({
        "rig": "pilot-paired-v1",
        "provider_mode": provider_label,
        "model": model_label,
        "profile": profile_name,
        "tasks": test_bank.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        "task_count": test_bank.len(),
        "requested_tasks": pilot.tasks,
        "seeds": seeds_vec,
        "seed_count": pilot.seeds,
        "arms": pilot_arms.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "records_count": records_count,
        "records": records_json.clone(),
        "deltas": {
            "frozen_minus_off": delta_for("frozen"),
            "placebo_minus_off": delta_for("placebo"),
            "trace_minus_off": delta_for("trace"),
            "oracle_minus_off": delta_for("oracle"),
        },
        "paired_deltas": deltas_list,
        "leading_indicator": {
            "off": leading_for("off"),
            "placebo": leading_for("placebo"),
            "frozen": leading_for("frozen"),
            "trace": leading_for("trace"),
            "oracle": leading_for("oracle"),
        },
        "leading_indicators": leading_list,
        "budget_tokens_limit": pilot.budget_tokens,
        "budget_used": budget_used,
        "budget_exceeded": budget_exceeded,
        "abort_reason": budget_exceeded.then_some("budget_exceeded"),
        "train_runs": train_runs,
        "train_episodes": train_runs,
        "train_verified": train_verified,
        "train_agent_verified": train_agent_verified,
        "train_lessons_written": train_lessons_written,
        "train_families": train_family_reports,
        "train_tokens_used": train_tokens_used,
        "train_snapshot_hash": train_snapshot_hash,
        "frozen_lessons": frozen_lessons.len(),
        "placebo_lessons": placebo_lessons.len(),
        "placebo_source_family": placebo_family.map(|f| f.as_str()),
        "placebo_placeholder": placebo_placeholder,
        "pilot_keep": pilot.keep,
        "pilot_trace": pilot.trace,
        "pilot_oracle": pilot.oracle,
        "trace_lessons_seeded": if pilot.trace {
            trace_lessons_by_family.len()
        } else {
            0
        },
        "trace_excerpt_families": if pilot.trace {
            trace_lessons_by_family.keys().cloned().collect::<Vec<_>>()
        } else {
            Vec::new()
        },
        "trace_families": trace_family_reports,
        "keep_report": keep_report_used
            .as_ref()
            .map(|p| p.display().to_string()),
        "keep_tasks": keep_ids,
        "notes": notes,
    });

    let report_path = pilot_report_path_for(&pilot.out);
    if let Some(parent) = pilot.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = report_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut lines = String::new();
    if let Some(arr) = records_json.as_array() {
        for record in arr {
            lines.push_str(&serde_json::to_string(record)?);
            lines.push('\n');
        }
    }
    std::fs::write(&pilot.out, &lines)?;
    std::fs::write(
        &report_path,
        format!("{}\n", serde_json::to_string_pretty(&report_json)?),
    )?;
    let _ = std::fs::remove_dir_all(&train_root);

    if json {
        println!("{}", serde_json::to_string_pretty(&report_json)?);
    } else {
        println!(
            "eval bench --pilot: tasks={} seeds={} arms={} ({}) records={records_count} \
             budget_used={budget_used} budget_exceeded={budget_exceeded}",
            test_bank.len(),
            pilot.seeds,
            pilot_arms.len(),
            pilot_arms
                .iter()
                .map(|a| a.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        println!("records: {}", pilot.out.display());
        println!("report: {}", report_path.display());
    }
    if budget_exceeded {
        eprintln!(
            "budget_exceeded: pilot stopped at {budget_used} tokens \
             (cap {}); records-so-far and report written to {}",
            pilot.budget_tokens,
            report_path.display()
        );
        std::process::exit(2);
    }
    Ok(())
}

/// `primecortex eval bench --pilot --screen` — Phase-1 screening
/// entry (pc23; Opus R4 Q2/Q5): instead of the paired pilot (no
/// train phase), screen the hidden-checker variants of the test
/// split with [`primecortex_eval::suite::screen_tasks`] (off x3 +
/// oracle x2 per task; oracle = the family's hand-written lesson
/// through the frozen injection pipeline) and print the
/// ScreenReport as JSON to stdout. The same JSON is written to
/// `screen-report.json` next to `--pilot-out`; its path is noted
/// on stderr so stdout stays parseable JSON. `--fake` stays fake;
/// otherwise the real provider is picked exactly like the pilot
/// path. The screening runner has no budget cap, so a set
/// `--pilot-budget-tokens` is warned about and ignored here.
async fn cmd_eval_bench_screen(
    flags: Flags,
    profile_name: &str,
    pilot: PilotCliOpts,
) -> anyhow::Result<()> {
    use primecortex_eval::suite::{PilotArm, ScreenOpts, screen_tasks};

    // Stall shadow first, same enforcement as the pilot path.
    let stall_env_before = std::env::var("PRIMECORTEX_STALL_MODE").ok();
    // SAFETY: same rationale as `cmd_eval_bench_pilot` — this runs
    // at screen-command start, before any agent or worker thread
    // is spawned in this dedicated process.
    unsafe {
        std::env::set_var("PRIMECORTEX_STALL_MODE", "shadow");
    }
    eprintln!(
        "screen: stall shadow enforced via PRIMECORTEX_STALL_MODE=shadow \
         (env before screen: {})",
        stall_env_before.as_deref().unwrap_or("<unset>")
    );
    if pilot.budget_tokens > 0 {
        eprintln!(
            "warning: --screen ignores --pilot-budget-tokens={} \
             (screening runner has no budget cap)",
            pilot.budget_tokens
        );
    }
    if pilot.trace || pilot.oracle {
        eprintln!(
            "warning: --screen ignores --pilot-trace/--pilot-oracle (screening \
             always runs off + oracle-via-frozen; trace excerpts need a \
             train phase)"
        );
    }

    // Provider: --fake stays fake; otherwise the existing
    // pick_provider path builds the live provider, like the pilot.
    let provider: Arc<dyn Provider> = if flags.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();

    let mut cfg = flags_agent_config(&flags);
    if let Some(parsed) = primecortex_tools::HarnessProfile::parse(profile_name) {
        cfg.profile = parsed;
    }
    cfg.checkpoints = false;
    let tools = registry();

    // Selection: hidden variants of the test split, round-robin
    // over families exactly like the pilot test-task selection.
    let bank = primecortex_eval::builtin_taskbank();
    let mut selected: Vec<primecortex_eval::TaskBankTask> = Vec::new();
    let mut round = 0usize;
    while selected.len() < pilot.tasks {
        let mut progressed = false;
        for family in primecortex_eval::TaskFamily::all() {
            let fam_tests: Vec<&primecortex_eval::TaskBankTask> = bank
                .iter()
                .filter(|t| t.family == family && t.split == primecortex_eval::TaskSplit::Test)
                .collect();
            if let Some(task) = fam_tests.get(round)
                && selected.len() < pilot.tasks
            {
                selected.push((*task).hidden_variant());
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }
    let suite_tasks: Vec<primecortex_eval::SuiteTask> =
        selected.iter().map(|t| t.to_suite_task()).collect();

    let factory_provider = Arc::clone(&provider);
    let make_provider = move |_task: &primecortex_eval::SuiteTask, _arm: PilotArm, _seed: u64| {
        Arc::clone(&factory_provider)
    };
    let opts = ScreenOpts {
        provider_label: provider_label.clone(),
        ..ScreenOpts::default()
    };
    let report = screen_tasks(&suite_tasks, &opts, tools, cfg, make_provider).await;

    let report_path = match pilot.out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("screen-report.json"),
        _ => PathBuf::from("screen-report.json"),
    };
    if let Some(parent) = report_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let json_pretty = serde_json::to_string_pretty(&report.to_json())?;
    std::fs::write(&report_path, format!("{json_pretty}\n"))?;
    println!("{json_pretty}");
    eprintln!("screen-report: {}", report_path.display());
    Ok(())
}

/// `primecortex eval bench [--held-out] [--profile rich|minimal|bash-only]
/// [--json] [--fake]` — artifact-state bench rig v2. With `--pilot`
/// this becomes the live paired learning-proof entry (see
/// [`cmd_eval_bench_pilot`]); without it the rig-v2 behaviour below
/// is unchanged.
///
/// Scores post-run workspace state in a fresh temp dir per scenario
/// (never model text, never the agent exit). Builtin scenarios are
/// fake-scripted: this measures rig correctness, not model quality,
/// and no live model is called on this path. Exit codes: 0 = every
/// included run passed; 1 = some run failed (incl. cheat flags);
/// 2 = unsupported profile (results were produced under the rich
/// config and must not be cited as that profile's numbers).
async fn cmd_eval_bench(args: &[String]) -> anyhow::Result<()> {
    // Bench-specific flags are peeled off here (not via `Flags`) so the
    // legacy `eval`/`bench` flag surface stays untouched.
    let mut include_held_out = false;
    let mut json = false;
    let mut profile_name = "rich".to_owned();
    // Pilot flags (pc20): peeled like the bench flags above; invalid
    // numeric values exit 2 here, before any run starts.
    let mut pilot = false;
    let mut screen = false;
    let mut pilot_keep = false;
    let mut pilot_keep_report: Option<PathBuf> = None;
    let mut pilot_trace = false;
    let mut pilot_oracle = false;
    let mut pilot_tasks: usize = 3;
    let mut pilot_seeds: usize = 3;
    let mut pilot_budget_tokens: u64 = 0;
    let mut pilot_out = PathBuf::from("pilot-records.jsonl");
    let mut rest: Vec<String> = Vec::new();
    let mut i = 1; // args[0] == "bench"
    while i < args.len() {
        match args[i].as_str() {
            "--held-out" => include_held_out = true,
            "--json" => json = true,
            "--pilot" => pilot = true,
            "--screen" => {
                // Screening runs on the pilot flag surface; it
                // implies --pilot (the bench --pilot --screen form).
                screen = true;
                pilot = true;
            }
            "--pilot-keep" => {
                // Keep-mode runs only screening survivors; like
                // --screen it implies --pilot (pc24).
                pilot_keep = true;
                pilot = true;
            }
            "--pilot-trace" => {
                // Trace-retrieval contrast mode (pc26): only
                // off/frozen/trace arms run; implies --pilot.
                pilot_trace = true;
                pilot = true;
            }
            "--pilot-oracle" => {
                // Add the oracle arm to the pilot arms (pc26);
                // implies --pilot.
                pilot_oracle = true;
                pilot = true;
            }
            "--pilot-keep-report" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_keep_report = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("invalid --pilot-keep-report (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-tasks" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_tasks = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-tasks {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-seeds" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_seeds = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-seeds {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-budget-tokens" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<u64>().ok()) {
                    Some(v) => pilot_budget_tokens = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-budget-tokens {:?} \
                             (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-out" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_out = PathBuf::from(v),
                    None => {
                        eprintln!("invalid --pilot-out (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--profile" => {
                i += 1;
                profile_name = args.get(i).cloned().unwrap_or_default();
            }
            other => {
                if let Some(v) = other.strip_prefix("--profile=") {
                    profile_name = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--pilot-tasks=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_tasks = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-tasks {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-seeds=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_seeds = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-seeds {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-budget-tokens=") {
                    match v.parse::<u64>() {
                        Ok(parsed) => pilot_budget_tokens = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-budget-tokens {v:?} \
                                 (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-out=") {
                    pilot_out = PathBuf::from(v);
                } else if let Some(v) = other.strip_prefix("--pilot-keep-report=") {
                    pilot_keep_report = Some(PathBuf::from(v));
                } else {
                    rest.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    let Some(profile) = primecortex_eval::HarnessProfile::parse(&profile_name) else {
        eprintln!("unknown --profile {profile_name:?} (expected rich|minimal|bash-only)");
        std::process::exit(2);
    };
    if pilot {
        let flags = parse_flags(&rest)?;
        let pilot_opts = PilotCliOpts {
            tasks: pilot_tasks,
            seeds: pilot_seeds,
            budget_tokens: pilot_budget_tokens,
            out: pilot_out,
            keep: pilot_keep,
            keep_report: pilot_keep_report,
            trace: pilot_trace,
            oracle: pilot_oracle,
        };
        if screen {
            return cmd_eval_bench_screen(flags, &profile_name, pilot_opts).await;
        }
        return cmd_eval_bench_pilot(flags, &profile_name, json, pilot_opts).await;
    }
    let flags = parse_flags(&rest)?;
    // Base provider is the deterministic fake; scenarios carrying a
    // fake script override it per run inside the rig. Either way this
    // command calls no live model (see BENCHMARKS.md, rig v2 section).
    let provider = Arc::new(FakeProvider::text_only("ready"));
    let cfg = flags_agent_config(&flags);
    let opts = primecortex_eval::ArtifactBenchOpts {
        include_held_out,
        profile,
    };
    let report = primecortex_eval::run_artifact_scenarios(
        provider,
        registry(),
        cfg,
        &primecortex_eval::ArtifactScenario::builtin_v2(),
        &opts,
    )
    .await;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| anyhow::anyhow!("{e}"))?
        );
    } else {
        println!(
            "eval bench (artifact-state rig v2; builtin scenarios fake-scripted — \
             rig correctness only, no live model)"
        );
        println!(
            "profile: {} {}",
            report.profile,
            if report.profile_supported {
                "(supported)"
            } else {
                "(UNSUPPORTED — see note)"
            }
        );
        if let Some(note) = &report.profile_note {
            eprintln!("profile note: {note}");
        }
        for run in &report.runs {
            println!(
                "{} [{}]: score={:.3} checks={}/{} {} ({} ms) agent_exit={}{}",
                run.name,
                run.split,
                run.check_score,
                run.checks_passed,
                run.checks_total,
                if run.passed { "PASS" } else { "FAIL" },
                run.millis,
                run.agent.exit,
                if run.disclosure.cheat_flags.is_empty() {
                    String::new()
                } else {
                    format!(" cheat_flags={:?}", run.disclosure.cheat_flags)
                },
            );
        }
        println!(
            "train: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
            report.train.runs,
            report.train.passed,
            report.train.pass_rate,
            report.train.mean_check_score
        );
        if let Some(held) = &report.held_out {
            println!(
                "held_out: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
                held.runs, held.passed, held.pass_rate, held.mean_check_score
            );
        }
        println!(
            "mean_check_score: {:.3}  cheat_flags: {}",
            report.mean_check_score, report.cheat_flags_total
        );
    }
    if !report.profile_supported {
        std::process::exit(2);
    }
    if report.runs.iter().any(|r| !r.passed) {
        std::process::exit(1);
    }
    Ok(())
}

async fn cmd_team_sync(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    let store = primecortex_vault::TeamSyncStore::open(&dir, vault)
        .map_err(|e| anyhow::anyhow!("open team sync store: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            let st = store.status();
            println!(
                "Node:       {}\nAuthor:     {}\nHub URL:    {}\nPeers:      {}\nAuto-Sync:  {}\nEntries:    {}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)"),
                if st.peers.is_empty() {
                    "(none)".to_owned()
                } else {
                    st.peers.join(", ")
                },
                st.auto_sync,
                st.entry_count,
            );
        }
        "share" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex team share \"<title>\" \"<body>\" [--topic <topic>] [--tags a,b]"
                );
            }
            let topic = args
                .windows(2)
                .find(|w| w[0] == "--topic")
                .map(|w| w[1].as_str())
                .unwrap_or("infra");
            let tags: Vec<String> = args
                .windows(2)
                .find(|w| w[0] == "--tags")
                .map(|w| {
                    w[1].split(',')
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let entry = store
                .publish_local(title, topic, body, tags, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let report = store.sync_with_peers().await;
            println!(
                "Shared team knowledge '{}' (id={}, pushed={}, pulled={})",
                entry.title, entry.id, report.pushed, report.pulled
            );
        }
        "recall" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .unwrap_or("");
            let entries = store.search(q, None, 20);
            if entries.is_empty() {
                println!("No team knowledge entries found.");
            } else {
                for e in entries {
                    println!(
                        "- [{}] {} (by {} @ {})\n  {}",
                        e.topic, e.title, e.author, e.node_id, e.body
                    );
                }
            }
        }
        "sync" => {
            let report = store.sync_with_peers().await;
            println!(
                "Synced with {} target(s): pushed={}, pulled={}, errors={}",
                report.synced_targets.len(),
                report.pushed,
                report.pulled,
                report.errors.len()
            );
            for err in report.errors {
                eprintln!("  warn: {err}");
            }
        }
        "config" => {
            let author = args
                .windows(2)
                .find(|w| w[0] == "--author")
                .map(|w| w[1].clone());
            let hub = args
                .windows(2)
                .find(|w| w[0] == "--hub")
                .map(|w| w[1].clone());
            let token = args
                .windows(2)
                .find(|w| w[0] == "--token")
                .map(|w| w[1].clone());
            let peers = args.windows(2).find(|w| w[0] == "--peers").map(|w| {
                w[1].split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
            let st = store
                .update_config(author, None, hub, peers, token, Some(true))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Updated team sync config: node={}, author={}, hub={}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)")
            );
        }
        other => {
            anyhow::bail!(
                "unknown team subcommand '{other}'. Try: status | share | recall | sync | config"
            );
        }
    }
    Ok(())
}

fn cmd_inbox(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::InboxStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open inbox: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let msgs = store.list(false);
            println!("Unread: {} / Total: {}", store.unread_count(), msgs.len());
            for m in msgs.into_iter().take(25) {
                let mark = if m.read { " " } else { "*" };
                println!(
                    "{mark} [{}|{}] {} — {}",
                    m.priority, m.source, m.title, m.body
                );
            }
        }
        "push" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex inbox push \"<title>\" \"<body>\" [--priority info|warn|urgent]"
                );
            }
            let prio = args
                .windows(2)
                .find(|w| w[0] == "--priority")
                .map(|w| w[1].as_str())
                .unwrap_or("info");
            let msg = store
                .push(title, body, prio, "cli", None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Pushed proactive inbox message '{}' (id={})",
                msg.title, msg.id
            );
        }
        "read-all" => {
            let n = store.mark_all_read().map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Marked {n} inbox message(s) as read.");
        }
        other => anyhow::bail!("unknown inbox subcommand '{other}'. Try: list | push | read-all"),
    }
    Ok(())
}

async fn cmd_connectors(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let catalog = primecortex_tools::NativePluginsConfig::load(&dir).views();
    match sub {
        "list" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let filtered: Vec<_> = catalog
                .into_iter()
                .filter(|p| {
                    q.is_empty()
                        || p.id.to_ascii_lowercase().contains(&q)
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.category.to_ascii_lowercase().contains(&q)
                })
                .collect();
            println!("Native Plugins ({}):", filtered.len());
            for p in filtered {
                println!(
                    "  {:<22} {:<16} {:<24} {}",
                    p.id, p.category, p.status_label, p.name
                );
            }
        }
        "test" => {
            let id = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or_else(|| anyhow::anyhow!("usage: primecortex connectors test <plugin_id>"))?;
            let res = primecortex_tools::test_enterprise_plugin(&dir, id)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        other => {
            anyhow::bail!("unknown connectors subcommand '{other}'. Try: list | search | test")
        }
    }
    Ok(())
}

async fn cmd_teams(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::TeamStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open teams store: {e}"))?;
    match sub {
        "list" => {
            let teams = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if teams.is_empty() {
                println!("no teams configured (in {})", dir.display());
            } else {
                for t in teams {
                    let members: Vec<&str> = t.members.iter().map(|m| m.name.as_str()).collect();
                    println!("{}  [{}]  {}", t.name, members.join(", "), t.description);
                }
            }
            Ok(())
        }
        "add" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex teams add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\""
                );
                std::process::exit(2);
            }
            let members: Vec<primecortex_orchestrate::TeamMember> = p[2]
                .split(',')
                .filter_map(|item| {
                    let item = item.trim();
                    if item.is_empty() {
                        return None;
                    }
                    let (name, prompt) = item
                        .split_once(':')
                        .map(|(n, pr)| (n.trim(), pr.trim()))
                        .unwrap_or((item, ""));
                    Some(primecortex_orchestrate::TeamMember {
                        name: name.to_owned(),
                        role: name.to_owned(),
                        system_prompt: prompt.to_owned(),
                    })
                })
                .collect();
            let saved = store
                .upsert(primecortex_orchestrate::BotTeam {
                    name: p[0].clone(),
                    description: p[1].clone(),
                    members,
                    coordinator_prompt: String::new(),
                    created_at: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "saved team {} ({} members)",
                saved.name,
                saved.members.len()
            );
            Ok(())
        }
        "run" => {
            let p = &flags.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex teams run \"<name>\" \"<goal>\"");
                std::process::exit(2);
            }
            let Some(team) = store.get(&p[0]).map_err(|e| anyhow::anyhow!("{e}"))? else {
                anyhow::bail!("unknown team `{}`", p[0]);
            };
            let profile = profile_or_exit2(&flags);
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
            let cfg = flags_agent_config(&flags);
            let out = primecortex_orchestrate::run_team(
                &team,
                &p[1..].join(" "),
                provider,
                tools,
                cfg,
                cwd(&flags),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            for m in &out.member_outcomes {
                println!("[{}] ({}): {}", m.label, m.status.kind(), m.summary);
            }
            println!("\n=== Synthesis ===\n{}", out.synthesis);
            Ok(())
        }
        other => {
            eprintln!("unknown teams subcommand: {other}");
            std::process::exit(2);
        }
    }
}

async fn cmd_routines(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::RoutineStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open routines store: {e}"))?;
    match sub {
        "list" => {
            let items = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if items.is_empty() {
                println!("no routines configured");
            } else {
                for r in items {
                    println!(
                        "{}  enabled={}  runs={}  {}",
                        r.id, r.enabled, r.run_count, r.name
                    );
                }
            }
            Ok(())
        }
        "add-webhook" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-webhook \"<id>\" \"<secret-env>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let secret_env = if p[1].trim().is_empty() || p[1].trim() == "-" {
                None
            } else {
                Some(p[1].trim().to_owned())
            };
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: p[0].clone(),
                    trigger: primecortex_orchestrate::RoutineTrigger::Webhook {
                        secret_env,
                        event: "*".to_owned(),
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.cwd.clone(),
                    enabled: true,
                    legacy_signature: false,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved webhook routine {}", saved.id);
            Ok(())
        }
        "add-digest" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-digest \"<id>\" \"<topic>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: format!("Digest: {}", p[1]),
                    trigger: primecortex_orchestrate::RoutineTrigger::Digest {
                        topic: p[1].clone(),
                        sources: Vec::new(),
                        every_secs: 86_400,
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.cwd.clone(),
                    enabled: true,
                    legacy_signature: false,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved digest routine {}", saved.id);
            Ok(())
        }
        other => {
            eprintln!("unknown routines subcommand: {other}");
            std::process::exit(2);
        }
    }
}

fn cmd_plugins(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" => {
            let list = primecortex_orchestrate::PluginStore::list(&dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            for p in list {
                println!(
                    "{} ({})  enabled={} — {}",
                    p.name, p.version, p.enabled, p.description
                );
            }
            Ok(())
        }
        "catalog" => {
            for p in primecortex_orchestrate::PluginStore::catalog() {
                println!("{} ({}) — {}", p.name, p.version, p.description);
            }
            Ok(())
        }
        "install" => {
            let Some(target) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins install <catalog-name|path-to-plugin>");
                std::process::exit(2);
            };
            let path = Path::new(target);
            let installed = if path.exists() {
                primecortex_orchestrate::PluginStore::install_from_path(&dir, path)
            } else {
                primecortex_orchestrate::PluginStore::install_from_catalog(&dir, target)
            }
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "installed plugin `{}` ({})",
                installed.name, installed.version
            );
            Ok(())
        }
        "enable" | "disable" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins {sub} <name>");
                std::process::exit(2);
            };
            let enabled = sub == "enable";
            let updated = primecortex_orchestrate::PluginStore::set_enabled(&dir, name, enabled)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("plugin `{}` enabled={}", updated.name, updated.enabled);
            Ok(())
        }
        "remove" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins remove <name>");
                std::process::exit(2);
            };
            let removed = primecortex_orchestrate::PluginStore::remove(&dir, name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed plugin `{name}`")
                } else {
                    format!(
                        "plugin `{name}` is not a user-installed directory (built-in plugins can be disabled with `plugins disable {name}`)"
                    )
                }
            );
            Ok(())
        }
        "init" => {
            let p = &flags.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex plugins init \"<name>\" \"<desc>\"");
                std::process::exit(2);
            }
            let path = primecortex_orchestrate::PluginStore::init(&dir, &p[0], &p[1..].join(" "))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created plugin manifest at {}", path.display());
            Ok(())
        }
        other => {
            eprintln!("unknown plugins subcommand: {other}");
            std::process::exit(2);
        }
    }
}

fn cmd_providers(args: &[String], direct_connect: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let (sub, rest): (&str, &[String]) = if direct_connect {
        ("connect", args)
    } else {
        let s = args.first().map(String::as_str).unwrap_or("list");
        let r: &[String] = if args.is_empty() { &[] } else { &args[1..] };
        (s, r)
    };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let mut cfg = ProvidersConfig::load(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" | "catalog" => {
            for c in cfg.custom_providers.values() {
                let active = if cfg.active_provider.as_deref() == Some(c.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{active} {:<16} {:<24} [custom   ] wire={:<16} model={} url={}",
                    c.id,
                    c.name,
                    c.wire.as_str(),
                    c.default_model,
                    c.base_url
                );
            }
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for spec in PROVIDER_CATALOG {
                let status = cfg.status_label(spec);
                let active = if cfg.active_provider.as_deref() == Some(spec.id) {
                    "*"
                } else {
                    " "
                };
                let key_preview = cfg
                    .effective_key(spec)
                    .map(|k| format!(" key={}", mask_key(&k)))
                    .unwrap_or_default();
                if let Err(e) = writeln!(
                    out,
                    "{active} {:<16} {:<24} [{:<9}] wire={:<16} model={}{}",
                    spec.id,
                    spec.name,
                    status,
                    spec.wire.as_str(),
                    cfg.effective_model(spec),
                    key_preview
                ) {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
            Ok(())
        }
        "connect" => {
            let Some(id) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect <id> [--base-url URL] [--model M]\n\
                     run `primecortex providers list` for all supported IDs (or use Ctrl-P in `primecortex`)."
                );
                std::process::exit(2);
            };
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}` — run `primecortex providers list`");
                std::process::exit(2);
            };
            let key = if let Some(inline_key) = flags.positional.get(1) {
                inline_key.clone()
            } else if spec.key_optional {
                String::new()
            } else if std::io::stdin().is_terminal() {
                eprint!(
                    "API key for {} ({}; leave blank to keep existing/env): ",
                    spec.name, spec.env_var
                );
                use std::io::Write;
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim().to_owned()
            } else {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim().to_owned()
            };
            cfg.connect_provider(
                spec.id,
                key.clone(),
                flags.base_url.clone(),
                flags.model.clone(),
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected `{}` (model={}, saved 0600 at {})",
                spec.id,
                cfg.effective_model(spec),
                path.display()
            );
            Ok(())
        }
        "connect-custom" => {
            let Some(slug) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect-custom <slug> <base_url> [api_key] [--model M] [--base-url URL]"
                );
                std::process::exit(2);
            };
            let base_url = flags
                .base_url
                .clone()
                .or_else(|| flags.positional.get(1).cloned())
                .unwrap_or_default();
            if base_url.trim().is_empty() {
                eprintln!("connect-custom requires <base_url> or --base-url URL");
                std::process::exit(2);
            }
            let api_key = flags.positional.get(2).cloned().unwrap_or_default();
            let model = flags.model.clone().unwrap_or_else(|| "default".to_owned());
            let wire_str = flags
                .positional
                .get(3)
                .map(String::as_str)
                .unwrap_or("chat_completions");
            let wire = match wire_str {
                "responses" => primecortex_provider::catalog::WireKind::Responses,
                "messages" => primecortex_provider::catalog::WireKind::Messages,
                "gemini" => primecortex_provider::catalog::WireKind::Gemini,
                "vertex" => primecortex_provider::catalog::WireKind::Vertex,
                "azure_foundry" | "foundry" | "azure" => {
                    primecortex_provider::catalog::WireKind::AzureFoundry
                }
                _ => primecortex_provider::catalog::WireKind::ChatCompletions,
            };
            cfg.save_custom_provider(
                primecortex_provider::catalog::CustomProviderSpec {
                    id: slug.clone(),
                    name: slug.clone(),
                    wire,
                    base_url,
                    api_key,
                    default_model: model.clone(),
                    enabled: true,
                    allowed_models: None,
                    only_discovered: false,
                },
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected custom provider `{slug}` (model={model}, saved 0600 at {})",
                path.display()
            );
            Ok(())
        }
        "use" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers use <id> [--model M]");
                std::process::exit(2);
            };
            let slug_norm = id.trim().to_ascii_lowercase();
            if let Some(custom) = cfg.custom_providers.get(&slug_norm).cloned() {
                cfg.active_provider = Some(custom.id.clone());
                cfg.active_model = Some(
                    flags
                        .model
                        .clone()
                        .unwrap_or_else(|| custom.default_model.clone()),
                );
                cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "active provider set to custom `{}` (model={})",
                    custom.id,
                    cfg.active_model.as_deref().unwrap_or(&custom.default_model)
                );
                return Ok(());
            }
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}`");
                std::process::exit(2);
            };
            cfg.active_provider = Some(spec.id.to_owned());
            if let Some(m) = &flags.model {
                cfg.active_model = Some(m.clone());
            } else if cfg.active_model.is_none() {
                cfg.active_model = Some(cfg.effective_model(spec));
            }
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "active provider set to `{}` (model={})",
                spec.id,
                cfg.effective_model(spec)
            );
            Ok(())
        }
        "remove" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers remove <id>");
                std::process::exit(2);
            };
            let removed = cfg.remove_provider(id);
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed saved credentials for `{id}`")
                } else {
                    format!("no saved credentials for `{id}`")
                }
            );
            Ok(())
        }
        other => {
            eprintln!("unknown providers subcommand: {other}");
            std::process::exit(2);
        }
    }
}

async fn cmd_oauth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" | "status" => {
            let store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            for p in primecortex_provider::oauth::OAUTH_PROFILES {
                let status = if store.get(p.provider_id).is_some() {
                    "connected"
                } else {
                    "not connected"
                };
                println!("{:<14} {:<30} [{}]", p.provider_id, p.label, status);
            }
        }
        "start" | "login" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!(
                    "usage: primecortex oauth start <provider> (openai-codex|anthropic|google|kiro)"
                );
            };
            let Some(prof) = primecortex_provider::oauth::find_oauth_profile(pid) else {
                anyhow::bail!("no OAuth profile for provider {pid}");
            };
            let sess = primecortex_provider::oauth::start_pkce_session(prof, None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("provider:      {}", prof.provider_id);
            println!("authorize_url: {}", sess.authorize_url);
            println!("redirect_uri:  {}", sess.redirect_uri);
            println!("note:          {}", prof.note);
        }
        "logout" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!("usage: primecortex oauth logout <provider>");
            };
            let mut store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            let removed = store
                .remove(pid, &dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("oauth logout {pid}: removed={removed}");
        }
        other => anyhow::bail!("unknown oauth subcommand {other:?} (list|start|logout)"),
    }
    Ok(())
}

fn cmd_vault(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.join("vault"));
    let db =
        primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "status" => {
            println!("vault:   {}", vault_dir.display());
            println!("docs:    {}", db.doc_count());
            println!("edges:   {}", db.edge_count());
            println!(
                "head:    {}",
                vcs.head().unwrap_or_else(|| "(empty)".into())
            );
        }
        "search" => {
            let q = rest.join(" ");
            let hits = db.search(&q, None, 15);
            for (i, h) in hits.iter().enumerate() {
                println!(
                    "{}. [{}] {} (score {:.2})",
                    i + 1,
                    h.doc.category,
                    h.doc.key,
                    h.score
                );
            }
        }
        "log" => {
            for c in vcs.log(20) {
                println!(
                    "{} {} ({}) — {}",
                    &c.sha[..12.min(c.sha.len())],
                    c.author,
                    c.timestamp,
                    c.message
                );
            }
        }
        "sync" => {
            let report = vcs
                .sync_with_git_remote("primecortex cli vault sync")
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "synced: pulled={} pushed={} branch={} ({})",
                report.pulled, report.pushed, report.branch, report.detail
            );
        }
        other => anyhow::bail!("unknown vault subcommand {other:?} (status|search|log|sync)"),
    }
    Ok(())
}

async fn cmd_a2a(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("card");
    match sub {
        "card" => {
            let base = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "http://127.0.0.1:8765".to_owned());
            let card = primecortex_a2a::AgentCard::primecortex_default(&base);
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        "discover" => {
            let Some(url) = args.get(1) else {
                anyhow::bail!("usage: primecortex a2a discover <base-url>");
            };
            let card = primecortex_a2a::discover_agent(url)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        other => anyhow::bail!("unknown a2a subcommand {other:?} (card|discover)"),
    }
    Ok(())
}

fn cmd_audit(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    if let Some(id_str) = &flags.otel {
        let id: SessionId = id_str
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid session id `{id_str}`: {e}"))?;
        let otel = store
            .export_otel_json(id)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("{}", serde_json::to_string_pretty(&otel)?);
        return Ok(());
    }
    let days = flags.days.unwrap_or(90).clamp(1, 365);
    let limit = flags.limit.unwrap_or(100);
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let rows = store
        .query_action_audit(since, limit)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if rows.is_empty() {
        println!("no recorded actions in the last {days} days");
    } else {
        for r in rows {
            println!(
                "{}  [{}]  {}  {}  session={}  {}",
                r.created_at, r.kind, r.tool, r.status, r.session_id, r.detail
            );
        }
    }
    Ok(())
}

const USAGE: &str = "usage: primecortex <command> [options]\n\
  run \"<prompt>\" [--cwd DIR] [--model M] [--reasoning E] [--role R] [--config FILE] [--profile rich|smart|minimal|bash-only] [--max-context-tokens N] [--keep-recent N] [--approve-all|--deny-gated] [--data-dir DIR] [--fake] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD]\n\
  repl|chat [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--profile rich|smart|minimal|bash-only] [--max-context-tokens N] [--data-dir DIR]   (alias: sessions resume <id>)\n\
  tui [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--max-context-tokens N] [--data-dir DIR] [--approve-all|--deny-gated] [--fake]   (needs a TTY)\n\
  team|team-sync status|share \"<title>\" \"<body>\" [--topic T] [--tags a,b]|recall \"<q>\"|sync|config [--author A] [--hub URL] [--peers U1,U2] [--token T]\n\
  inbox list|push \"<title>\" \"<body>\" [--priority info|warn|urgent]|read-all\n\
  connectors list|search \"<q>\"|test <plugin_id>\n\
  version|--version|-V\n\
  sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\" [--limit N] [--role user|assistant|system|tool]|tree [--max-depth N]|ledger <id> [--limit N]|verify <id>|replay <id> [--limit N]\n\
  models [--provider …] [--model M]\n\
  providers list|connect <id> [--base-url URL] [--model M]|use <id> [--model M]|remove <id>   (alias: `connect <id>`)\n\
  doctor [--online] [--data-dir DIR]\n\
  voice status   (STT/TTS configuration probe; no model calls)\n\
  setup|onboard [--data-dir DIR]                 (guided 4-step setup wizard: provider, GitHub, MCP presets, theme)\n\
  github status|connect [PAT]|disconnect         (connect GitHub token + Official Remote GitHub MCP)\n\
  mcp list|catalog|install|add|remove|tools|serve (manage MCP servers in <data-dir>/mcp.toml or expose built-ins over stdio)\n\
  memory recall \"<query>\" [--limit N]|add [--kind fact|preference|lesson|procedure|insight] \"<text>\"|lessons|list|reflect [--force]|insight add|edit|upvote|downvote <id>\n\
  reflect list [--session ID]|show <n>   (episodic reflection buffer, newest first; positional = session id or --session)\n\
  playbook list|show <id>|prune|curate   (ACE evolving playbook: heading/bullet/helpful/harmful; curate = curator cycle over fresh lessons)\n\
  skills list|select \"<prompt>\"|promote <name> --score E [--force]|show <name>|extract <name> [--text TEXT|--file PATH]|audit [<name>|all] [--context] (extract writes one inactive candidate and never overwrites an active skill; promote is eval-gated + audit-gated; audit = heuristic prose-malware scan of front-matter + body, exit 1 on high finding)\n\
  teams list|add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\"|run \"<name>\" \"<goal>\" [--data-dir DIR] [--fake]\n\
  routines list|add-webhook \"<id>\" \"<secret-env>\" \"<prompt>\"|add-digest \"<id>\" \"<topic>\" \"<prompt>\" [--data-dir DIR]\n\
  plugins list|catalog|install <name|path>|enable <name>|disable <name>|remove <name>|init \"<name>\" \"<desc>\" [--data-dir DIR]\n\
  audit [--days=90] [--limit=50] [--otel=SESSION_ID] [--data-dir DIR]   (90-day action recording + OTLP JSON export)\n\
  schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--max-concurrent N] [--catch-up skip|once|catch-up] [--heartbeat SECONDS] [--approve-all|--deny-gated] [--data-dir DIR] [--fake]\n\
    wave <label=goal> [<label=goal> …] [--fake] [--cwd DIR] [--data-dir DIR]   (parallel subagents; bus transcript printed)\n\
  batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--cwd DIR] [--data-dir DIR]   (one prompt per line → JSONL)\n\
  daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--daemon-heartbeat \"id|prompt|seconds\"]   (detached keep-alive; no systemd)\n\
  harness list|show <kind> [key]|rollback <audit-id>|audit [--data-dir DIR]   (continual harness CRUD over the unified stores — skills live in <data>/skills; base prompt immutable)\n\
  refine [--focus TEXT] [--apply] [--no-gate] [--fake] [--cwd DIR] [--data-dir DIR]   (two-phase harness refinement: plan over a harness snapshot, plan-only by default; --apply runs the real eval gate and applies; PRIMECORTEX_REFINE_GATE=0 disables the gate)\n\
  schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--max-concurrent N] [--catch-up skip|once|catch-up] [--heartbeat SECONDS] [--approve-all|--deny-gated] [--data-dir DIR] [--fake]\n\
  goal \"<text>\" [--session ID]|goal show [--session ID]|goal clear [--session ID]   (durable autonomy goal + goal turn)\n\
  wave \"<prompt>\" [--agents N] [--cwd DIR] [--data-dir DIR] [--fake] [--profile rich|minimal|bash-only]   (parallel subagent wave, JSON outcomes; Ctrl-C cancels)\n\
  rollback [--session ID] [--latest|<checkpoint-id>] [--cwd DIR]   (list/restore filesystem checkpoints)\n\
  eval|bench [--external] [--probe-only]|serve [--acp] [...flags]|acp [...flags]   (ACP stdio server; Dirigent launches `serve --acp`; bench --probe-only reports installed/not-installed per harness and exits 0)\n\
  eval bench [--held-out] [--profile rich|minimal|bash-only] [--json] [--fake]   (artifact-state bench rig v2: fresh temp workspace per scenario, file-state checks only; default train split only, --held-out adds heldout reported separately; profiles filter the scenario toolset; unknown profile exits 2)\n\
  eval bench --pilot [--pilot-tasks N] [--pilot-seeds N] [--pilot-budget-tokens N] [--pilot-out PATH] [--pilot-keep] [--pilot-keep-report PATH] [--pilot-trace] [--pilot-oracle] [--model M] [--provider P] [--fake]   (paired learning proof: per-family train phase in ReadWrite, frozen lesson store, arms off/placebo/frozen over test tasks; hard total token budget (0=unlimited+warning), stall shadow enforced; writes JSONL records to --pilot-out (default pilot-records.jsonl) + pilot-report.json next to it; exit 2 on budget_exceeded; --screen instead screens hidden-checker variants of the test split (off x3 + oracle x2, no train phase) and prints the ScreenReport JSON to stdout + screen-report.json next to --pilot-out; --pilot-keep instead runs only the hidden tasks kept in the screening report (default ./screen-report.json, override --pilot-keep-report; missing report = honest error before any run) and seeds the placebo arm with forced, token-matched foreign lessons; --pilot-trace instead runs only arms off/frozen/trace (one top-1 verified-episode excerpt lesson per family, collected in-memory during the train phase, no persisted traces) and --pilot-oracle adds the oracle arm)\n\
  telegram [--fake] [--data-dir DIR] [--cwd DIR] [--model M] [--approve-all|--deny-gated]   (Telegram bot gateway: long-poll getUpdates, mandatory PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS allowlist, token only from PRIMECORTEX_TELEGRAM_BOT_TOKEN; Ctrl-C stops)\n\
  discord [--data-dir DIR] [--cwd DIR] [--model M] [--approve-all|--deny-gated]   (Discord Gateway v10 WebSocket + REST adapter; PRIMECORTEX_DISCORD_BOT_TOKEN, PRIMECORTEX_DISCORD_ALLOWED_CHANNELS)\n\
  slack [--host H] [--port 8766] [--data-dir DIR] [--cwd DIR]   (Slack Events API HTTP webhook + chat.postMessage; PRIMECORTEX_SLACK_BOT_TOKEN, PRIMECORTEX_SLACK_SIGNING_SECRET, PRIMECORTEX_SLACK_ALLOWED_CHANNELS)\n\
  whatsapp [--host H] [--port 8767] [--data-dir DIR] [--cwd DIR]   (Meta WhatsApp Cloud API webhook; PRIMECORTEX_WHATSAPP_TOKEN, PRIMECORTEX_WHATSAPP_PHONE_ID, PRIMECORTEX_WHATSAPP_VERIFY_TOKEN, PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS)\n\
Env: PRIMECORTEX_BASE_URL, PRIMECORTEX_API_KEY, PRIMECORTEX_MODEL, PRIMECORTEX_PROVIDER, PRIMECORTEX_REASONING, PRIMECORTEX_DATA_DIR, PRIMECORTEX_CONFIG, PRIMECORTEX_ROLE, PRIMECORTEX_MAX_CONTEXT_TOKENS, PRIMECORTEX_KEEP_RECENT, PRIMECORTEX_EMBEDDER, PRIMECORTEX_EMBEDDING_MODEL, PRIMECORTEX_PERSONALITY, PRIMECORTEX_PERSONALITY_FILE, PRIMECORTEX_LEARNING (0=off), PRIMECORTEX_EFFECT_LEDGER (0=off), PRIMECORTEX_PAGE_BUDGET, PRIMECORTEX_PROFILE (smart|rich|minimal|bash-only), PRIMECORTEX_SANDBOX_BACKEND (local|docker|remote), PRIMECORTEX_IMAGE_BASE_URL, PRIMECORTEX_AUDIO_BASE_URL, PRIMECORTEX_TELEGRAM_BOT_TOKEN, PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS, PRIMECORTEX_TELEGRAM_API_BASE, PRIMECORTEX_TRIFECTA=off|confirm|block (lethal-trifecta egress policy; --approve-all is explicit riskier opt-in), AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION";
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (command, args): (&str, &[String]) = if argv.is_empty() {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, &[])
    } else if matches!(argv[0].as_str(), "--help" | "-h" | "--version" | "-V") {
        (argv[0].as_str(), &argv[1..])
    } else if argv[0].starts_with('-') {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, argv.as_slice())
    } else {
        (argv[0].as_str(), &argv[1..])
    };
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
        "eval" => {
            // `primecortex eval bench ...` is the artifact-state rig v2
            // (separate command path below); bare `primecortex eval`
            // keeps the legacy text-turn behaviour (with --profile).
            let is_bench = args.first().map(String::as_str) == Some("bench");
            if is_bench {
                cmd_eval_bench(args).await?;
            }
            if !is_bench {
                let flags = parse_flags(args)?;
                // Stable --profile semantics for eval callers: a known
                // profile filters the scenario toolset below; an unknown
                // value prints the unsupported message (with the list)
                // and exits 2 — no panic, no silent rich fallback.
                let profile = profile_or_exit2(&flags);
                let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
                let mut cfg = agent_config(flags.reasoning.as_deref());
                cfg.profile = profile;
                // Eval stays bit-stable by default; the learning layer
                // joins only with an explicit paging budget (reflections
                // off in eval — scores must not depend on run history).
                if !learning_disabled()
                    && let Some(budget) = flags.page_budget.filter(|b| *b > 0).or_else(|| {
                        env_nonempty("PRIMECORTEX_PAGE_BUDGET")
                            .and_then(|v| v.parse::<usize>().ok().filter(|b| *b > 0))
                    })
                {
                    cfg.paging_budget = Some(budget);
                }
                let cwd = cwd(&flags);
                let scenarios = Scenario::builtin();
                let eval_tools = Arc::new(profiled_registry(&registry(), profile));
                let report = run_scenarios(provider, eval_tools, cfg, cwd, &scenarios).await;
                for s in &report.scores {
                    println!("{}: score={:.3} ({} ms)", s.name, s.score, s.millis);
                }
                println!("mean: {:.3}", report.mean);
                if report.mean < 0.5 {
                    std::process::exit(1);
                }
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
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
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
            let mut cfg = cfg;
            attach_learning(
                &mut cfg,
                &flags,
                &store,
                &data,
                pick_provider_for_review(&flags),
            );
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
            cmd_doctor(args, online).await?;
        }
        "voice" => cmd_voice(args).await?,
        "web" => cmd_web(args).await?,
        "auth" => cmd_auth(args)?,
        "telegram" => cmd_telegram(args).await?,
        "discord" => cmd_discord(args).await?,
        "slack" => cmd_slack(args).await?,
        "nextcloud-talk" | "talk" => cmd_nextcloud_talk(args).await?,
        "whatsapp" => cmd_whatsapp(args).await?,
        "handoff" => cmd_handoff(args).await?,
        "mcp" => cmd_mcp(args).await?,
        "github" => cmd_github(args)?,
        "setup" | "onboard" => cmd_setup(args)?,
        "memory" => cmd_memory_async(args).await?,
        "skills" => cmd_skills(args).await?,
        "schedule" => cmd_schedule(args).await?,
        "wave" => cmd_wave(args).await?,
        "batch" => cmd_batch(args).await?,
        "daemon" => cmd_daemon(args).await?,
        "harness" => cmd_harness(args)?,
        "refine" => cmd_refine(args).await?,
        "goal" => cmd_goal(args).await?,
        "rollback" => cmd_rollback(args).await?,
        "reflect" => cmd_reflect(args).await?,
        "playbook" => cmd_playbook(args).await?,
        "teams" => cmd_teams(args).await?,
        "team" | "team-sync" => cmd_team_sync(args).await?,
        "inbox" => cmd_inbox(args)?,
        "connectors" => cmd_connectors(args).await?,
        "version" | "--version" | "-V" => {
            println!("primecortex {}", env!("CARGO_PKG_VERSION"));
        }
        "routines" => cmd_routines(args).await?,
        "plugins" => cmd_plugins(args)?,
        "providers" => cmd_providers(args, false)?,
        "connect" => cmd_providers(args, true)?,
        "oauth" => cmd_oauth(args).await?,
        "vault" => cmd_vault(args)?,
        "a2a" => cmd_a2a(args).await?,
        "audit" => cmd_audit(args)?,
        "bench" => {
            // Cross-harness fake bench (--external probes foreign CLIs honestly;
            // --probe-only reports the probe alone and always exits 0).
            let flags = parse_flags(args)?;
            if flags.probe_only {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
                // Exit 0 even when nothing is installed: a probe is a
                // report, not a measurement. Default bench behaviour
                // (fake scenarios + mean gate) is unchanged below.
                return Ok(());
            }
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let cwd = cwd(&flags);
            let mut fake = FakeProvider::text_only("ready");
            fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
                id: "c1".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "Cargo.toml" }),
            }];
            let rows = primecortex_eval::run_fake_bench(
                Arc::new(fake),
                registry(),
                flags_agent_config(&flags),
                cwd,
            )
            .await;
            let _ = provider;
            for row in &rows {
                println!(
                    "{}: score={:.3} ({} ms) {}",
                    row.scenario,
                    row.score,
                    row.millis,
                    if row.passed { "PASS" } else { "FAIL" }
                );
            }
            let mean = if rows.is_empty() {
                0.0
            } else {
                rows.iter().map(|r| r.score).sum::<f32>() / rows.len() as f32
            };
            println!("mean: {mean:.3}");
            if flags.external {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
            }
            if mean < 0.5 {
                std::process::exit(1);
            }
        }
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

#[cfg(test)]
mod learning_builder_tests {
    use super::*;

    #[test]
    fn attach_learning_env_and_wiring_serial() {
        // Single serial test: env vars are process-global.
        for (value, expected) in [
            (Some("0"), true),
            (Some("false"), true),
            (Some("OFF"), true),
            (Some("no"), true),
            (Some("1"), false),
            (Some("true"), false),
            (Some("on"), false),
            (None, false),
        ] {
            unsafe {
                match value {
                    Some(v) => std::env::set_var("PRIMECORTEX_LEARNING", v),
                    None => std::env::remove_var("PRIMECORTEX_LEARNING"),
                }
            }
            assert_eq!(learning_disabled(), expected, "value={value:?}");
        }
        unsafe {
            std::env::remove_var("PRIMECORTEX_LEARNING");
            std::env::remove_var("PRIMECORTEX_PAGE_BUDGET");
            std::env::remove_var("PRIMECORTEX_SIDE_MODEL");
        }
        let dir = crate::data_dir(&Flags::default());
        let sessions = primecortex_cli::open_session_store(&dir).expect("sessions");
        let memory = primecortex_cli::open_memory_store(&dir).expect("memory");
        let mut seeded = primecortex_types::MemoryEntry::new(
            primecortex_types::MemoryKind::Lesson,
            "Testing: reproduce first [helpful=1 harmful=0]",
        );
        seeded.tags = vec!["playbook".to_owned()];
        memory.upsert(&seeded).expect("seed");
        // Seed one ACTIVE skill where the `skills` commands read it
        // (`<data>/skills/<name>/SKILL.md`): attach_learning must
        // wire the registry for turn-start injection.
        let skill_root = dir.join("skills").join("flaky-helper");
        std::fs::create_dir_all(&skill_root).expect("mkdir skill");
        std::fs::write(
            skill_root.join("SKILL.md"),
            "---\nname: flaky-helper\ndescription: stabilize flaky tests\nwhen_to_use: flaky\nversion: 1\nstatus: active\neval_score: 0.9\n---\nReproduce races before patching.\n",
        )
        .expect("write skill");
        let mut cfg = primecortex_core::AgentConfig::default();
        let flags = Flags {
            page_budget: Some(321),
            ..Flags::default()
        };
        attach_learning(
            &mut cfg,
            &flags,
            &sessions,
            &dir,
            Arc::new(FakeProvider::text_only("ready")),
        );
        assert!(cfg.reflections.is_some());
        assert!(cfg.reflector_provider.is_some());
        assert!(
            cfg.profile_store.is_some(),
            "learning on -> profile store attached (same memory open as playbook)"
        );
        assert_eq!(cfg.paging_budget, Some(321));
        let playbook = cfg.playbook.expect("playbook loaded");
        assert_eq!(playbook.len(), 1);
        assert_eq!(playbook[0].heading, "Testing");
        assert!(
            cfg.side_provider.is_none(),
            "PRIMECORTEX_SIDE_MODEL unset -> no side provider (previous behaviour)"
        );
        assert!(
            cfg.skill_registry.is_some(),
            "learning on -> skill registry attached (same data dir as `skills` commands)"
        );
        // Side-call routing (2.3): non-empty PRIMECORTEX_SIDE_MODEL
        // attaches a side provider built on the existing live path
        // (dummy key: building a provider never touches network and
        // the provider is never called here); empty = unset = None.
        unsafe {
            std::env::set_var("PRIMECORTEX_API_KEY", "test-key-never-used");
            std::env::set_var("PRIMECORTEX_SIDE_MODEL", "");
        }
        let mut cfg_empty_side = primecortex_core::AgentConfig::default();
        attach_learning(
            &mut cfg_empty_side,
            &flags,
            &sessions,
            &dir,
            Arc::new(FakeProvider::text_only("ready")),
        );
        assert!(
            cfg_empty_side.side_provider.is_none(),
            "PRIMECORTEX_SIDE_MODEL='' -> no side provider (previous behaviour)"
        );
        unsafe {
            std::env::set_var("PRIMECORTEX_SIDE_MODEL", "cheap-side-model");
        }
        let mut cfg_side = primecortex_core::AgentConfig::default();
        attach_learning(
            &mut cfg_side,
            &flags,
            &sessions,
            &dir,
            Arc::new(FakeProvider::text_only("ready")),
        );
        let side = cfg_side
            .side_provider
            .expect("PRIMECORTEX_SIDE_MODEL set -> side provider attached");
        assert!(
            side.default_model() == "cheap-side-model" || side.slug() == "fake",
            "side provider must carry the side model (fake wire ignores model ids), got slug={} model={}",
            side.slug(),
            side.default_model()
        );
        // Opt-out in same serial test (SIDE_MODEL still set: learning
        // off must still leave the side provider unset).
        unsafe {
            std::env::set_var("PRIMECORTEX_LEARNING", "0");
        }
        let mut cfg2 = primecortex_core::AgentConfig::default();
        attach_learning(
            &mut cfg2,
            &flags,
            &sessions,
            &dir,
            Arc::new(FakeProvider::text_only("ready")),
        );
        assert!(cfg2.reflections.is_none());
        assert!(cfg2.reflector_provider.is_none());
        assert!(cfg2.side_provider.is_none());
        assert!(cfg2.playbook.is_none());
        assert!(
            cfg2.profile_store.is_none(),
            "PRIMECORTEX_LEARNING=0 -> no profile store (no extraction)"
        );
        assert!(
            cfg2.skill_registry.is_none(),
            "PRIMECORTEX_LEARNING=0 -> no skill registry (no injection)"
        );
        assert_eq!(cfg2.paging_budget, None);
        unsafe {
            std::env::remove_var("PRIMECORTEX_LEARNING");
            std::env::remove_var("PRIMECORTEX_SIDE_MODEL");
            std::env::remove_var("PRIMECORTEX_API_KEY");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lesson_store_env_and_costly_p50_parse_pure() {
        // Pure value parsing (no env mutation): the env spellings
        // attach_learning wires in.
        use primecortex_memory::lessons::LessonStoreMode;
        assert_eq!(lesson_store_mode_from_value(None), None);
        assert_eq!(lesson_store_mode_from_value(Some("")), None);
        assert_eq!(lesson_store_mode_from_value(Some("bogus")), None);
        assert_eq!(
            lesson_store_mode_from_value(Some("off")),
            Some(LessonStoreMode::Off)
        );
        assert_eq!(
            lesson_store_mode_from_value(Some("readonly")),
            Some(LessonStoreMode::ReadOnly)
        );
        assert_eq!(
            lesson_store_mode_from_value(Some("READWRITE")),
            Some(LessonStoreMode::ReadWrite)
        );
        // Costly p50: digits only, positive.
        assert_eq!(costly_p50_override_from_value(None), None);
        assert_eq!(costly_p50_override_from_value(Some("")), None);
        assert_eq!(costly_p50_override_from_value(Some("42")), Some(42));
        assert_eq!(costly_p50_override_from_value(Some(" 7 ")), Some(7));
        assert_eq!(costly_p50_override_from_value(Some("0")), None);
        assert_eq!(costly_p50_override_from_value(Some("-3")), None);
        assert_eq!(costly_p50_override_from_value(Some("+3")), None);
        assert_eq!(costly_p50_override_from_value(Some("3.5")), None);
        assert_eq!(costly_p50_override_from_value(Some("abc")), None);
    }

    #[test]
    fn profile_resolution_precedence_and_unknown() {
        // Pure resolution: flag > env > smart; unknown = Err with list.
        assert_eq!(resolve_profile_from(None, None), Ok(HarnessProfile::Smart));
        assert_eq!(
            resolve_profile_from(None, Some("rich")),
            Ok(HarnessProfile::Rich)
        );
        assert_eq!(
            resolve_profile_from(None, Some("minimal")),
            Ok(HarnessProfile::Minimal)
        );
        assert_eq!(
            resolve_profile_from(None, Some("smart")),
            Ok(HarnessProfile::Smart)
        );
        assert_eq!(
            resolve_profile_from(Some("bash-only"), Some("minimal")),
            Ok(HarnessProfile::BashOnly),
            "flag wins over env"
        );
        let err = resolve_profile_from(Some("bogus"), None).expect_err("unknown must fail");
        assert!(err.contains("unsupported --profile"), "{err}");
        assert!(err.contains("rich, smart, minimal, bash-only"), "{err}");
        let err = resolve_profile_from(None, Some("nope")).expect_err("unknown env must fail");
        assert!(err.contains("unsupported"), "{err}");
    }

    #[test]
    fn parse_flags_accepts_profile_forms() {
        let spaced = parse_flags(&[
            "--profile".to_owned(),
            "minimal".to_owned(),
            "hi".to_owned(),
        ])
        .expect("parse spaced");
        assert_eq!(spaced.profile.as_deref(), Some("minimal"));

        let equals = parse_flags(&["--profile=bash-only".to_owned(), "hi".to_owned()])
            .expect("parse equals");
        assert_eq!(equals.profile.as_deref(), Some("bash-only"));

        // Unknown VALUES parse (raw storage); validation is the
        // command's job (exit 2 / unsupported text), never a parser
        // bail or panic — this is the stable eval-facing contract.
        let bogus = parse_flags(&["--profile".to_owned(), "bogus".to_owned()])
            .expect("bogus value still parses");
        assert_eq!(bogus.profile.as_deref(), Some("bogus"));
        assert!(resolve_profile_from(bogus.profile.as_deref(), None).is_err());

        // flags_agent_config carries the resolved profile (env-free
        // here because the flag is explicit).
        let cfg = flags_agent_config(&Flags {
            profile: Some("minimal".to_owned()),
            ..Flags::default()
        });
        assert_eq!(cfg.profile, HarnessProfile::Minimal);
    }
}

#[cfg(test)]
mod eval_bench_tests {
    //! CLI E2E for `primecortex eval bench` (artifact rig v2): spawns
    //! the real binary with `--fake` only — no keys, no live calls.

    fn bin() -> std::path::PathBuf {
        // Compile-time location when cargo provides it (integration
        // tests); otherwise walk up from this test binary to the
        // `debug` dir cargo built the real binary into. Note the bin
        // unit-test exe lives under `debug/build/<pkg>/<hash>/out/`,
        // so a fixed two-parents hop does NOT land next to the binary.
        if let Some(p) = option_env!("CARGO_BIN_EXE_primecortex") {
            return std::path::PathBuf::from(p);
        }
        let exe = std::env::current_exe().expect("test exe");
        for ancestor in exe.ancestors() {
            if ancestor.file_name().is_some_and(|n| n == "debug") {
                return ancestor.join("primecortex");
            }
        }
        panic!("no debug dir above test exe {}", exe.display());
    }

    fn run_eval_bench(args: &[&str]) -> std::process::Output {
        // Unique data dir per invocation: the bin tests run in
        // parallel threads, and two bench processes sharing one
        // sessions.db lock each other into infra failures.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(
                std::env::temp_dir()
                    .join(format!("pc-eval-bench-e2e-data-{}-{n}", std::process::id())),
            )
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.output().expect("spawn primecortex eval bench")
    }

    #[test]
    fn eval_bench_fake_train_passes_and_json_parses() {
        let out = run_eval_bench(&["--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "eval bench --json must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_str(text.trim()).expect("stdout must be parseable JSON");
        assert_eq!(parsed["rig"], "artifact-state-v2");
        assert_eq!(parsed["provider_mode"], "fake-scripted");
        assert_eq!(parsed["train"]["runs"], 5);
        assert_eq!(parsed["train"]["passed"], 5);
        assert!(parsed["held_out"].is_null(), "held_out absent by default");
        assert_eq!(parsed["cheat_flags_total"], 0);
    }

    #[test]
    fn eval_bench_held_out_adds_split_and_minimal_runs() {
        let out = run_eval_bench(&["--held-out", "--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "held-out run must exit 0 on the fake set, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_str(text.trim()).expect("parseable JSON");
        assert_eq!(parsed["held_out"]["runs"], 3);
        assert_eq!(parsed["held_out"]["passed"], 3);

        // minimal is a real profile since pc9-profiles merged: the
        // fake train scenarios run under the minimal toolset and pass.
        let out = run_eval_bench(&["--profile", "minimal", "--json"]);
        assert!(
            out.status.success(),
            "minimal bench run must exit 0 on the fake set, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value =
            serde_json::from_str(text.trim()).expect("json still printed");
        assert_eq!(parsed["profile"], "minimal");
        assert_eq!(parsed["profile_supported"], true);
        assert_eq!(parsed["train"]["passed"], 5);
    }

    /// Spawn `eval bench --pilot --fake` (2 tasks × 2 seeds) with the
    /// given token budget into a unique temp root; returns the output
    /// plus the records/report paths. Fake/local only — no keys, no
    /// live calls (env keys are removed from the child).
    fn run_pilot(budget: &str) -> (std::process::Output, std::path::PathBuf, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pc-pilot-e2e-{}-{n}", std::process::id()));
        let records = root.join("records.jsonl");
        let report = root.join("pilot-report.json");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-tasks",
                "2",
                "--pilot-seeds",
                "2",
                "--pilot-budget-tokens",
                budget,
                "--pilot-out",
            ])
            .arg(&records)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd.output().expect("spawn primecortex eval bench --pilot");
        (out, records, report)
    }

    #[test]
    fn eval_bench_pilot_fake_2x2_writes_records_and_report() {
        let (out, records, report) = run_pilot("1000000");
        let root = records.parent().expect("records parent").to_path_buf();
        assert!(
            out.status.success(),
            "pilot --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // JSONL records: 2 tasks × 2 seeds × 3 arms, one parseable
        // record per run.
        let records_text =
            String::from_utf8_lossy(&std::fs::read(&records).expect("records file written"))
                .into_owned();
        let lines: Vec<&str> = records_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), 12, "records lines: {lines:?}");
        let mut arms = std::collections::BTreeSet::new();
        for line in &lines {
            let record: serde_json::Value = serde_json::from_str(line).expect("record line parses");
            arms.insert(record["arm"].as_str().expect("arm").to_owned());
            assert!(record["task"].is_string(), "{record}");
            assert!(record["seed"].is_number(), "{record}");
        }
        assert_eq!(
            arms,
            ["frozen".to_owned(), "off".to_owned(), "placebo".to_owned()]
                .into_iter()
                .collect()
        );

        // Report: shape per PROOF-DESIGN pilot contract.
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).expect("report written"))
                .expect("report parses");
        assert_eq!(parsed["records_count"], 12, "{parsed}");
        assert_eq!(
            parsed["tasks"].as_array().expect("tasks").len(),
            2,
            "{parsed}"
        );
        assert_eq!(parsed["seeds"], serde_json::json!([1, 2]), "{parsed}");
        assert_eq!(
            parsed["arms"].as_array().expect("arms").len(),
            3,
            "{parsed}"
        );
        assert_eq!(parsed["budget_exceeded"], false, "{parsed}");
        assert_eq!(parsed["abort_reason"], serde_json::Value::Null, "{parsed}");
        assert!(
            parsed["budget_used"].as_u64().expect("budget_used") > 0,
            "{parsed}"
        );
        let hash = parsed["train_snapshot_hash"]
            .as_str()
            .expect("snapshot hash");
        assert_eq!(hash.len(), 64, "sha256 hex: {hash}");
        assert_eq!(
            parsed["deltas"]["frozen_minus_off"]["pairs"], 4,
            "frozen delta over complete pairs: {parsed}"
        );
        assert_eq!(
            parsed["deltas"]["placebo_minus_off"]["pairs"], 4,
            "placebo delta over complete pairs: {parsed}"
        );
        assert!(
            parsed["deltas"]["frozen_minus_off"]["ci95"].is_array(),
            "{parsed}"
        );
        assert_eq!(
            parsed["leading_indicator"]["frozen"]["sessions"], 4,
            "{parsed}"
        );
        assert_eq!(
            parsed["leading_indicator"]["off"]["sessions"], 4,
            "{parsed}"
        );
        // Fake train turns write no lessons: placebo stays the honest
        // placeholder and the frozen store is the empty snapshot.
        assert_eq!(parsed["placebo_placeholder"], true, "{parsed}");
        assert_eq!(parsed["frozen_lessons"], 0, "{parsed}");
        // Train report honesty (pc25): episodes / verified / lessons
        // are counted separately, total and per family. The fake
        // text-only provider writes nothing, so every train episode
        // is unverified (bank scorer) and writes no lesson — the
        // three numbers must still be present and distinct, with
        // fam-migration-name reporting its 2 episodes explicitly.
        assert_eq!(parsed["train_runs"], 7, "{parsed}");
        assert_eq!(parsed["train_episodes"], 7, "{parsed}");
        assert_eq!(parsed["train_verified"], 0, "{parsed}");
        assert_eq!(parsed["train_agent_verified"], 0, "{parsed}");
        assert_eq!(parsed["train_lessons_written"], 0, "{parsed}");
        let fams = parsed["train_families"].as_array().expect("train_families");
        assert_eq!(fams.len(), 3, "{parsed}");
        let migration = fams
            .iter()
            .find(|f| f["family"] == "fam-migration-name")
            .expect("migration family report");
        assert_eq!(migration["instances"], 2, "{migration}");
        assert_eq!(migration["episodes"], 2, "{migration}");
        assert_eq!(migration["verified"], 0, "{migration}");
        assert_eq!(migration["agent_verified"], 0, "{migration}");
        assert_eq!(migration["lessons_written"], 0, "{migration}");
        assert_eq!(migration["enumeration_complete"], true, "{migration}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pilot_all_lessons_enumerates_migration_scopes() {
        // Candidate (d) elimination: a lesson actually stored with
        // scope `migrations/**` (or `*.sql`) IS found by the pilot
        // scope-probe enumeration and reproduces the store snapshot
        // hash — enumeration does not lose migration lessons.
        let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
        for scope in ["migrations/**", "*.sql"] {
            let mut lesson = primecortex_memory::Lesson::new(
                "distilled migration advice",
                primecortex_memory::LessonProvenance::verified("s-enum", "s-enum", 1_700_000_000),
            );
            lesson.scope_glob = scope.to_owned();
            store.upsert_lesson(&lesson).expect("upsert");
        }
        let enumerated = crate::pilot_all_lessons(&store);
        assert_eq!(enumerated.len(), 2, "{enumerated:?}");
        let store_hash = store.lesson_store_snapshot_hash().expect("store hash");
        let enum_hash = primecortex_memory::lessons::lesson_store_snapshot_hash(&enumerated);
        assert_eq!(enum_hash, store_hash, "enumeration reproduces the snapshot");
    }

    #[test]
    fn eval_bench_pilot_budget_cap_aborts_exit2_with_report() {
        let (out, records, report) = run_pilot("1");
        let root = records.parent().expect("records parent").to_path_buf();
        assert_eq!(
            out.status.code(),
            Some(2),
            "budget abort must exit 2, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(records.exists(), "records file must exist on abort");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).expect("report written"))
                .expect("report parses");
        assert_eq!(parsed["budget_exceeded"], true, "{parsed}");
        assert_eq!(parsed["abort_reason"], "budget_exceeded", "{parsed}");
        assert!(
            parsed["budget_used"].as_u64().expect("budget_used") > 1,
            "the 1-token cap must actually be exceeded: {parsed}"
        );
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|s| s.contains("budget_exceeded"))),
            "report notes must name the abort reason: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_screen_fake_prints_screen_report_json() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pc-screen-e2e-{}-{n}", std::process::id()));
        let out_path = root.join("records.jsonl");
        let report_path = root.join("screen-report.json");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args(["--pilot", "--screen", "--pilot-tasks", "2", "--pilot-out"])
            .arg(&out_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd.output().expect("spawn primecortex eval bench --screen");
        assert!(
            out.status.success(),
            "screen --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // Stdout is the ScreenReport JSON (Phase-1 screening shape).
        let parsed: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
                .expect("stdout must be parseable JSON");
        assert_eq!(parsed["rig"], "screen-tasks-v1", "{parsed}");
        assert_eq!(parsed["seeds_off"], 3, "{parsed}");
        assert_eq!(parsed["seeds_oracle"], 2, "{parsed}");
        assert_eq!(parsed["task_count"], 2, "{parsed}");
        // The text-only fake writes nothing: off 0/3, oracle 0/2,
        // nothing kept — an honest fake screening, not a pass.
        assert_eq!(parsed["kept_tasks"], 0, "{parsed}");
        for task in parsed["tasks"].as_array().expect("tasks") {
            let id = task["id"].as_str().expect("id");
            assert!(
                id.ends_with(":hidden"),
                "screened task must be a hidden variant: {task}"
            );
            assert_eq!(task["off_passes"], 0, "{task}");
            assert_eq!(task["oracle_passes"], 0, "{task}");
            assert_eq!(task["keep"], false, "{task}");
        }

        // The same report lands in screen-report.json next to
        // --pilot-out.
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&report_path).expect("screen-report.json written"),
        )
        .expect("written report parses");
        assert_eq!(written["rig"], "screen-tasks-v1", "{written}");
        assert_eq!(written["task_count"], 2, "{written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pilot_keep_ids_parse_screen_report_shape() {
        let value = serde_json::json!({
            "rig": "screen-tasks-v1",
            "tasks": [
                {"id": "a:hidden", "keep": true},
                {"id": "b:hidden", "keep": false},
                {"id": "c:hidden", "keep": true},
            ],
        });
        assert_eq!(
            super::pilot_keep_ids_from_report(&value).expect("kept ids"),
            ["a:hidden", "c:hidden"]
        );
        let err = super::pilot_keep_ids_from_report(&serde_json::json!({}))
            .expect_err("missing tasks array must error");
        assert!(err.contains("tasks"), "{err}");
        let err = super::pilot_keep_ids_from_report(&serde_json::json!({
            "tasks": [{"id": "a:hidden"}]
        }))
        .expect_err("missing keep flag must error");
        assert!(err.contains("keep"), "{err}");
        assert_eq!(
            super::pilot_keep_report_path(None),
            std::path::PathBuf::from("screen-report.json"),
            "default keep report is ./screen-report.json"
        );
        assert_eq!(
            super::pilot_keep_report_path(Some(std::path::Path::new("elsewhere/r.json"))),
            std::path::PathBuf::from("elsewhere/r.json")
        );
    }

    /// Spawn `eval bench --pilot --pilot-keep --fake` with cwd =
    /// `root` (so the default `./screen-report.json` resolves
    /// there), 1 seed, generous budget. Fixture/missing variants
    /// differ only in whether the caller wrote the report first.
    fn run_pilot_keep_spawn(root: &std::path::Path) -> std::process::Output {
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .current_dir(root)
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-keep",
                "--pilot-tasks",
                "3",
                "--pilot-seeds",
                "1",
                "--pilot-budget-tokens",
                "1000000",
                "--pilot-out",
            ])
            .arg(root.join("records.jsonl"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.output()
            .expect("spawn primecortex eval bench --pilot-keep")
    }

    #[test]
    fn eval_bench_pilot_keep_missing_report_is_honest_error() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-keep-missing-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        // No screen-report.json in the cwd: the run must fail
        // honestly (naming the missing file + the --screen hint)
        // before writing anything.
        let out = run_pilot_keep_spawn(&root);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success(),
            "--pilot-keep without a screening report must fail, stdout: {} stderr: {stderr}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(stderr.contains("--pilot-keep"), "{stderr}");
        assert!(stderr.contains("screen-report.json"), "{stderr}");
        assert!(
            stderr.contains("--screen"),
            "error must hint at running --screen first: {stderr}"
        );
        assert!(
            !root.join("records.jsonl").exists(),
            "no records written on the honest-error path"
        );
        assert!(
            !root.join("pilot-report.json").exists(),
            "no pilot report written on the honest-error path"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_pilot_keep_runs_only_kept_hidden_tasks() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-keep-fixture-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        let hidden_ids: Vec<String> = primecortex_eval::builtin_taskbank()
            .iter()
            .filter(|t| t.split == primecortex_eval::TaskSplit::Test)
            .map(|t| t.hidden_variant().id)
            .collect();
        let kept = hidden_ids[0].clone();
        let dropped = hidden_ids[1].clone();
        let fixture = serde_json::json!({
            "rig": "screen-tasks-v1",
            "tasks": [
                {"id": kept, "keep": true},
                {"id": dropped, "keep": false},
            ],
        });
        std::fs::write(
            root.join("screen-report.json"),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&fixture).expect("fixture json")
            ),
        )
        .expect("fixture screen report");
        let out = run_pilot_keep_spawn(&root);
        assert!(
            out.status.success(),
            "pilot-keep --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("pilot-report.json")).expect("report written"),
        )
        .expect("report parses");
        // Only the kept hidden task ran — the dropped id and the
        // --pilot-tasks=3 selection are both absent.
        assert_eq!(
            parsed["tasks"],
            serde_json::json!([kept]),
            "keep mode runs only kept tasks: {parsed}"
        );
        assert_eq!(parsed["pilot_keep"], true, "{parsed}");
        assert_eq!(parsed["keep_tasks"], serde_json::json!([kept]), "{parsed}");
        assert_eq!(
            parsed["records_count"], 3,
            "1 kept task x 1 seed x 3 arms: {parsed}"
        );
        let records_text =
            String::from_utf8_lossy(&std::fs::read(root.join("records.jsonl")).expect("records"))
                .into_owned();
        for line in records_text.lines().filter(|l| !l.trim().is_empty()) {
            let record: serde_json::Value = serde_json::from_str(line).expect("record parses");
            assert_eq!(record["task"], kept, "only the kept task ran: {record}");
        }
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes.iter().any(|n| n
                .as_str()
                .is_some_and(|s| s.contains("placebo force (pc24)"))),
            "report notes disclose the forced-placebo seeding: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_pilot_trace_fake_runs_only_contrast_arms() {
        // pc26 CLI wiring, fake/local only: --pilot-trace (plus
        // --pilot-oracle) runs exactly off/frozen/trace/oracle on
        // the same seed; the text-only fake verifies no train
        // episode, so the trace arm is the honest empty arm
        // (seeded=0) rather than a fabricated excerpt.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-trace-e2e-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        let records = root.join("records.jsonl");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-trace",
                "--pilot-oracle",
                "--pilot-tasks",
                "1",
                "--pilot-seeds",
                "1",
                "--pilot-budget-tokens",
                "1000000",
                "--pilot-out",
            ])
            .arg(&records)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd
            .output()
            .expect("spawn primecortex eval bench --pilot-trace");
        assert!(
            out.status.success(),
            "pilot-trace --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let records_text =
            String::from_utf8_lossy(&std::fs::read(&records).expect("records written"))
                .into_owned();
        let mut arms = std::collections::BTreeSet::new();
        for line in records_text.lines().filter(|l| !l.trim().is_empty()) {
            let record: serde_json::Value = serde_json::from_str(line).expect("record parses");
            arms.insert(record["arm"].as_str().expect("arm").to_owned());
        }
        assert_eq!(
            arms,
            ["frozen", "off", "oracle", "trace"]
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>(),
            "only the contrast arms ran: {records_text}"
        );
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("pilot-report.json")).expect("report"),
        )
        .expect("report parses");
        assert_eq!(parsed["pilot_trace"], true, "{parsed}");
        assert_eq!(parsed["pilot_oracle"], true, "{parsed}");
        assert_eq!(
            parsed["arms"],
            serde_json::json!(["off", "frozen", "trace", "oracle"]),
            "{parsed}"
        );
        assert_eq!(
            parsed["trace_lessons_seeded"], 0,
            "fake train verifies nothing -> honest empty trace: {parsed}"
        );
        let families = parsed["trace_families"].as_array().expect("trace families");
        assert_eq!(families.len(), 1, "{parsed}");
        assert_eq!(families[0]["seeded"], false, "{parsed}");
        assert_eq!(families[0]["verified_episodes"], 0, "{parsed}");
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|s| s.contains("trace arm (pc26)"))),
            "report notes disclose the trace arm: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
