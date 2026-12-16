//! Agent construction: learning-layer wiring, ACP server builder, tool
//! registry (with MCP), profile resolution, and `AgentConfig` builders.

use super::*;

/// Attach the learning layer (Reflexion buffer + ACE playbook +
/// MemGPT paging) to an [`AgentConfig`] for one invocation.
///
/// - **Opt-in only (T9)**: the learning layer (reflections, profile
///   extraction, playbook, harness prompt notes, lessons, skill
///   *distillation/creation*, paging) attaches only when enabled by
///   `--learning`, `PRIMECORTEX_LEARNING=1|true|on|yes`, or the
///   routing-config key `learning = true` (precedence in that
///   order; `PRIMECORTEX_LEARNING=0|false|off|no` forces off).
///   Default OFF — no learning output without an explicit opt-in.
///   The skill *registry* is the exception (see Skills below):
///   user-installed skills are capabilities, not learning output,
///   and attach regardless of this opt-in.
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
///   This attach is independent of the learning opt-in above:
///   skills are user-provided capabilities, so the registry loads
///   whenever it is non-empty, learning on or off.
/// - **Paging**: `--page-budget N` / `$PRIMECORTEX_PAGE_BUDGET`
///   (estimated tokens). Composes BEFORE compaction folding and is
///   reversible (`memory.page_in`); compaction signatures unchanged.
/// - **Production holdout (Opus Runde 6 Q4)**: `build_agent` runs
///   the per-session assignment (`apply_holdout_assignment`) after
///   this attach, with the session id known; split knobs come from
///   `PRIMECORTEX_HOLDOUT_PCT` (digits, 0..=100, default 0 — holdout
///   is opt-in, T9) and
///   `PRIMECORTEX_HOLDOUT_SALT` (default `primecortex-holdout-v1`,
///   fixed in code). Env tunes the SPLIT only — the arm itself is
///   the deterministic per-(session, project) hash draw persisted
///   in `sessions.holdout_arm`, never a per-process env flip
///   (clusters sessions, Opus Q4). An explicit
///   `PRIMECORTEX_LESSON_STORE=off|readonly|holdout` always wins
///   over the draw.
pub(crate) fn attach_learning(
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
    // Skills registry (same unified store as the `skills` commands
    // and the harness K component: `<data>/skills`). Loaded BEFORE
    // the learning opt-in gate: skills are user-provided
    // capabilities, not learning output, so they inject whether
    // learning is on or off (G1 — moving this below the gate
    // silently dropped every user skill in default-off surfaces).
    // Broken files are skipped with warnings (see `load_skills`) —
    // one bad SKILL.md never disables injection for valid skills.
    if let Ok(registry) = load_skills(data)
        && !registry.is_empty()
    {
        cfg.skill_registry = Some(Arc::new(std::sync::Mutex::new(registry)));
    }
    if !learning_enabled(flags) {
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
    // (Skill registry already attached above, before the opt-in
    // gate — user skills inject independent of learning.)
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
pub(crate) fn lesson_store_mode_from_value(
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
pub(crate) fn costly_p50_override_from_value(value: Option<&str>) -> Option<usize> {
    let raw = value?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok().filter(|n| *n > 0)
}

/// Whether the learning layer is opted out for this invocation
/// (`PRIMECORTEX_LEARNING=0|false|off`, case-insensitive).
pub(crate) fn learning_disabled() -> bool {
    matches!(
        env_nonempty("PRIMECORTEX_LEARNING")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Whether learning is explicitly enabled by env
/// (`PRIMECORTEX_LEARNING=1|true|on|yes`, case-insensitive).
pub(crate) fn learning_env_enabled() -> bool {
    matches!(
        env_nonempty("PRIMECORTEX_LEARNING")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "on" | "yes")
    )
}

/// `learning` config key from routing-config TOML text: top-level
/// boolean `learning = true|false`. Anything else (missing key,
/// non-boolean, unparsable text) is `None` (no opinion).
pub(crate) fn learning_from_config_text(text: &str) -> Option<bool> {
    let value: toml::Value = toml::from_str(text).ok()?;
    value.get("learning")?.as_bool()
}

/// Learning config key from the invocation's routing config file
/// (`--config` / `$PRIMECORTEX_CONFIG`); unreadable/missing = `None`.
pub(crate) fn learning_from_config(flags: &Flags) -> Option<bool> {
    let path = routing_source(flags)?;
    let text = std::fs::read_to_string(path).ok()?;
    learning_from_config_text(&text)
}

/// Per-call output cap from a raw value (`PRIMECORTEX_MAX_OUTPUT_TOKENS`
/// or the routing-config `max_output_tokens` key): outer `None` =
/// no opinion (unset/empty/invalid — defaults apply); `Some(None)`
/// = provider default (`0`, `none`, `off`); `Some(Some(n))` = cap.
pub(crate) fn max_output_tokens_from_value(raw: Option<&str>) -> Option<Option<u32>> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.to_ascii_lowercase().as_str() {
        "none" | "off" => Some(None),
        _ => raw
            .parse::<u32>()
            .ok()
            .map(|n| if n == 0 { None } else { Some(n) }),
    }
}

/// `max_output_tokens` config key from routing-config TOML text:
/// top-level integer (`0` = provider default). Anything else
/// (missing key, non-integer, unparsable text) is `None`.
pub(crate) fn max_output_tokens_from_config_text(text: &str) -> Option<Option<u32>> {
    let value: toml::Value = toml::from_str(text).ok()?;
    let n = value.get("max_output_tokens")?.as_integer()?;
    u32::try_from(n)
        .ok()
        .map(|n| if n == 0 { None } else { Some(n) })
}

/// Effective per-call output cap (W5 T33): `--max-output-tokens`
/// flag > `PRIMECORTEX_MAX_OUTPUT_TOKENS` env > routing-config
/// `max_output_tokens` > core default
/// ([`primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS`]). Flag `0`
/// selects the provider default explicitly.
pub(crate) fn resolve_max_output_tokens(
    flag: Option<u32>,
    env: Option<Option<u32>>,
    config: Option<Option<u32>>,
) -> Option<u32> {
    if let Some(n) = flag {
        return if n == 0 { None } else { Some(n) };
    }
    if let Some(v) = env {
        return v;
    }
    if let Some(v) = config {
        return v;
    }
    Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)
}

/// [`resolve_max_output_tokens`] for one invocation's flags + env +
/// routing config (same file/env reads as the learning key).
pub(crate) fn max_output_tokens_for_flags(flags: &Flags) -> Option<u32> {
    let env =
        max_output_tokens_from_value(env_nonempty("PRIMECORTEX_MAX_OUTPUT_TOKENS").as_deref());
    let config = routing_source(flags)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| max_output_tokens_from_config_text(&text));
    resolve_max_output_tokens(flags.max_output_tokens, env, config)
}

/// Effective learning mode for one invocation (T9 opt-in):
/// `--learning` flag > `PRIMECORTEX_LEARNING` env (explicit on or
/// off) > routing-config `learning` key > off. Pure precedence over
/// the three [`learning_from_config_text`]-style inputs plus env;
/// [`learning_enabled`] layers the live env/file reads on top.
pub(crate) fn learning_enabled_from(
    flag: bool,
    env_enabled: bool,
    env_disabled: bool,
    config: Option<bool>,
) -> bool {
    if flag {
        return true;
    }
    if env_disabled {
        return false;
    }
    if env_enabled {
        return true;
    }
    config.unwrap_or(false)
}

/// [`learning_enabled_from`] for one invocation's flags + env +
/// routing config.
pub(crate) fn learning_enabled(flags: &Flags) -> bool {
    learning_enabled_from(
        flags.learning,
        learning_env_enabled(),
        learning_disabled(),
        learning_from_config(flags),
    )
}

/// Build the ACP server for this invocation (compactor attached only
/// when a token budget is configured).
pub(crate) fn build_acp_server(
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

pub(crate) fn registry() -> Arc<ToolRegistry> {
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
pub(crate) async fn registry_with_mcp(
    data: &Path,
) -> anyhow::Result<(Arc<ToolRegistry>, LoadedMcp)> {
    registry_with_mcp_for(data, HarnessProfile::Rich).await
}

/// Like [`registry_with_mcp`], then filtered through
/// [`profiled_registry`]: under `minimal`/`bash-only` MCP tools are
/// dropped too (none of their names are on the profile allowlists) —
/// the profile is the whole offered toolset, not built-ins only.
/// `Rich` is the identity (historical behaviour).
pub(crate) fn vault_prompt_addendum(data: &Path) -> String {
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

pub(crate) async fn registry_with_mcp_for(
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
pub(crate) fn resolve_profile_from(
    flag: Option<&str>,
    env: Option<&str>,
) -> Result<HarnessProfile, String> {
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
pub(crate) fn resolve_profile(flags: &Flags) -> Result<HarnessProfile, String> {
    resolve_profile_from(
        flags.profile.as_deref(),
        env_nonempty("PRIMECORTEX_PROFILE").as_deref(),
    )
}

/// Validated profile resolution for agent-building commands
/// (run/repl/wave/eval): an unknown `--profile`/`$PRIMECORTEX_PROFILE`
/// value prints the unsupported message with the supported list and
/// exits 2 — never a panic, never a silent `rich` fallback.
pub(crate) fn profile_or_exit2(flags: &Flags) -> HarnessProfile {
    match resolve_profile(flags) {
        Ok(profile) => profile,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn agent_config(reasoning_override: Option<&str>) -> AgentConfig {
    agent_config_for(reasoning_override, None)
}

pub(crate) fn agent_config_for(
    reasoning_override: Option<&str>,
    personality: Option<&str>,
) -> AgentConfig {
    let reasoning = reasoning_override
        .map(str::to_owned)
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| AgentConfig::default().reasoning_effort);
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
        // Per-call output cap from env for helper paths without
        // Flags (TUI/ACP factories); invalid/unset keeps the core
        // default. `flags_agent_config` layers flag > env > config.
        max_output_tokens: max_output_tokens_from_value(
            env_nonempty("PRIMECORTEX_MAX_OUTPUT_TOKENS").as_deref(),
        )
        .unwrap_or(Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)),
        // Env profile as the global default for helper paths that
        // build configs without Flags (TUI factory, ACP). Unknown
        // env values fall back to rich HERE; the validated commands
        // (run/repl/wave/eval) exit 2 via profile_or_exit2 first.
        profile: resolve_profile_from(None, env_nonempty("PRIMECORTEX_PROFILE").as_deref())
            .unwrap_or_default(),
        ..AgentConfig::default()
    }
}

/// One reasoning-effort precedence chain for every CLI surface
/// (CLI-9): explicit `--reasoning` flag > `PRIMECORTEX_REASONING`
/// env > per-role routing-config `reasoning_effort` > the core
/// [`AgentConfig::default`] effort (`high`). The CLI default matches
/// core — surfaces that start from `AgentConfig::default()` (TUI/ACP
/// factories) and flag-built agents now agree.
#[must_use]
pub(crate) fn resolve_reasoning_effort(
    flag: Option<&str>,
    env: Option<&str>,
    route: Option<&str>,
) -> String {
    flag.or(env)
        .or(route)
        .map(str::to_owned)
        .unwrap_or_else(|| AgentConfig::default().reasoning_effort)
}

pub(crate) fn flags_agent_config(flags: &Flags) -> AgentConfig {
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
    // CLI-9: the per-role routing effort reaches the agent here
    // (below env and flag, above the core default).
    cfg.reasoning_effort = resolve_reasoning_effort(
        flags.reasoning.as_deref(),
        env_nonempty("PRIMECORTEX_REASONING").as_deref(),
        route_reasoning_effort(flags, flags_role(flags)).as_deref(),
    );
    // Per-call output cap (W5 T33): flag > env > routing-config
    // key > core default 16384; 0/none on any layer = provider default.
    cfg.max_output_tokens = max_output_tokens_for_flags(flags);
    cfg
}

/// Layer the `--self-refine N` flag onto an [`AgentConfig`]
/// (clamped to the core hard cap).
pub(crate) fn with_self_refine(mut cfg: AgentConfig, rounds: Option<usize>) -> AgentConfig {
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
pub(crate) fn approver_for(
    approve_all: bool,
    deny_gated: bool,
) -> primecortex_core::agent::Approver {
    if approve_all {
        approve_all_approver()
    } else if deny_gated || !stdin_is_terminal() {
        deny_all_approver()
    } else {
        terminal_approver()
    }
}

/// Like [`approver_for`], but the interactive terminal approver
/// offers `always` and saves an exact-args rule into
/// `data_dir/rules.toml` (`None` keeps the plain yes/no prompt).
pub(crate) fn approver_for_with_remember(
    approve_all: bool,
    deny_gated: bool,
    data_dir: Option<std::path::PathBuf>,
) -> primecortex_core::agent::Approver {
    if approve_all {
        approve_all_approver()
    } else if deny_gated || !stdin_is_terminal() {
        deny_all_approver()
    } else {
        match data_dir {
            Some(dir) => primecortex_cli::terminal_approver_with_remember(dir),
            None => terminal_approver(),
        }
    }
}

/// Trust/gate wiring for one built agent (findings A1/A3): install
/// the Code Mode [`primecortex_tools::CallGate`] so inner
/// `codemode.execute` calls run through this agent's real pipeline
/// (rules + guardrails + trifecta + hooks + approval). Call AFTER
/// hooks and approvers are attached — the gate captures them.
/// Workspace trust itself is enforced at load time by
/// `PolicyRuleSet::load_default` / `HooksConfig::load_default`
/// (both take the data dir and consult the trust store); this
/// helper is the single place the gate gets attached for the
/// central builder surfaces (run/repl/gateways).
pub(crate) fn attach_codemode_gate(
    agent: primecortex_core::Agent,
    session_id: &str,
) -> primecortex_core::Agent {
    agent.with_codemode_gate(session_id.to_owned())
}

/// Foreign-tool skill compat dirs for this home: `$HOME/.claude/skills`
/// and `$HOME/.agents/skills`, existing dirs only, in that order.
fn skill_compat_dirs_for(home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home else {
        return Vec::new();
    };
    [".claude/skills", ".agents/skills"]
        .into_iter()
        .map(|rel| home.join(rel))
        .filter(|p| p.is_dir())
        .collect()
}

/// Compat dirs enabled by `PRIMECORTEX_SKILL_COMPAT=1` (opt-in; unset
/// behaviour unchanged — no compat skills are loaded).
fn skill_compat_dirs() -> Vec<PathBuf> {
    if std::env::var("PRIMECORTEX_SKILL_COMPAT").is_ok_and(|v| v.trim() == "1") {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        skill_compat_dirs_for(home.as_deref())
    } else {
        Vec::new()
    }
}

pub(crate) fn load_skills(dir: &Path) -> anyhow::Result<SkillRegistry> {
    let root = skills_dir(dir);
    let team_dir = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir());
    let ws_dir = std::env::current_dir()
        .ok()
        .map(|d| d.join(".primecortex").join("skills"))
        .filter(|p| p.is_dir());
    let compat_dirs = skill_compat_dirs();
    if !root.exists() && team_dir.is_none() && ws_dir.is_none() && compat_dirs.is_empty() {
        return Ok(SkillRegistry::new());
    }
    let reg = SkillRegistry::load_layered_compat(
        &root,
        ws_dir.as_deref(),
        team_dir.as_deref(),
        &compat_dirs,
    )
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

#[cfg(test)]
mod learning_builder_tests;

#[cfg(test)]
mod skill_compat_tests {
    use super::skill_compat_dirs_for;
    use std::path::PathBuf;

    #[test]
    fn compat_dirs_are_existing_home_subdirs_in_order() {
        let base = std::env::temp_dir().join(format!("pc-clihome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let claude = base.join(".claude/skills");
        std::fs::create_dir_all(&claude).expect("mkdir claude");
        // `.agents/skills` absent → skipped; `.claude/skills` present → kept.
        let found = skill_compat_dirs_for(Some(&base));
        assert_eq!(found, vec![claude]);
        let agents = base.join(".agents/skills");
        std::fs::create_dir_all(&agents).expect("mkdir agents");
        let found = skill_compat_dirs_for(Some(&base));
        assert_eq!(
            found,
            vec![base.join(".claude/skills"), base.join(".agents/skills")],
            "claude dir precedes agents dir"
        );
        assert!(skill_compat_dirs_for(None).is_empty());
        assert_eq!(
            skill_compat_dirs_for(Some(PathBuf::from("no-such-home-xyz").as_path())),
            Vec::<PathBuf>::new()
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod reasoning_precedence_tests {
    use super::resolve_reasoning_effort;
    use primecortex_core::AgentConfig;

    /// CLI-9: flag > env > route > core default — and the CLI
    /// default is the core default, never a hardcoded `"max"`.
    #[test]
    fn reasoning_precedence_is_flag_env_route_core_default() {
        assert_eq!(
            resolve_reasoning_effort(Some("low"), Some("high"), Some("max")),
            "low"
        );
        assert_eq!(
            resolve_reasoning_effort(None, Some("high"), Some("max")),
            "high"
        );
        assert_eq!(resolve_reasoning_effort(None, None, Some("max")), "max");
        assert_eq!(
            resolve_reasoning_effort(None, None, None),
            AgentConfig::default().reasoning_effort
        );
        assert_ne!(resolve_reasoning_effort(None, None, None), "max");
    }
}
