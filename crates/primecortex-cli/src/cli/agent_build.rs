//! Agent construction: learning-layer wiring, ACP server builder, tool
//! registry (with MCP), profile resolution, and `AgentConfig` builders.

use super::*;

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
        let dir = data_dir(&Flags::default());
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
