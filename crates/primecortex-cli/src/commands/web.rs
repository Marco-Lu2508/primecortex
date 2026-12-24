//! `web` subcommand: start the loopback web UI/API server.

use super::*;

/// `primecortex web [--port N] [--host ADDR] [--data-dir DIR] [--cwd DIR] [--fake]`.
///
/// Serves the embedded web UI plus the session/chat SSE API and the
/// OpenAI-compatible `/v1/*` endpoints from this binary. Binds
/// `127.0.0.1` by default; a non-loopback `--host` warns loudly.
/// `PRIMECORTEX_WEB_TOKEN` gates `/api/*` and `/v1/*` when set.
/// There is no HTTPS in the binary — a reverse proxy belongs in
/// front for anything beyond loopback.
pub(crate) async fn cmd_web(args: &[String]) -> anyhow::Result<()> {
    // Backstop for panic paths: `serve` closes browser sessions
    // explicitly on its normal/error ends; this guard sync-closes
    // whatever remains if the command unwinds instead.
    let _browser_guard = BrowserCleanupGuard;
    let mut flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    primecortex_tools::builtins::media_suite::use_saved_provider_keys(&dir);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let workdir = cwd(&flags);
    let token = primecortex_cli::web::web_token_from_env();
    let mut web_cfg = with_self_refine(
        agent_config(flags.agent.reasoning.as_deref()),
        flags.agent.self_refine,
    );
    attach_app_learning(&mut web_cfg, &mut flags, &store, &dir);
    // One open store for the agent and the memory page.
    let memory = match &web_cfg.profile_store {
        Some(open) => Arc::clone(open),
        None => Arc::new(std::sync::Mutex::new(open_memory_store(&dir)?)),
    };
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
    let app_gate = Arc::new(primecortex_cli::web::Gate::new(Some(dir.clone())));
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
        .with_fake_locked(flags.common.fake),
    );
    let assistants: Arc<primecortex_orchestrate::AssistantStore> = Arc::new(
        primecortex_orchestrate::open_assistant_store(&dir)
            .map_err(|e| anyhow::anyhow!("open assistants store: {e}"))?,
    );
    let depth = flags
        .agent
        .delegation_depth
        .unwrap_or_else(primecortex_cli::web::delegation_depth_from_env);
    // The same directory the panel's "shared" session is opened with.
    primecortex_tools::set_browser_panel_profile(Some(dir.join("browser-profile").join("shared")));
    let skills_root = skills_dir(&dir);
    let _ = primecortex_skills::SkillRegistry::seed_builtin_skills(&skills_root);
    let auth_mgr = Arc::new(primecortex_cli::web::auth::AuthManager::from_env());
    let has_auth = token.is_some() || auth_mgr.is_auth_required(None);
    let port = flags.web.port.unwrap_or(8765);
    let host = flags
        .web
        .host
        .clone()
        .unwrap_or_else(|| primecortex_cli::web::web_default_bind().to_owned());
    let bind_ip =
        primecortex_cli::web::web_validate_bind(&host).map_err(|e| anyhow::anyhow!("{e}"))?;
    let addr = std::net::SocketAddr::new(bind_ip, port);
    // Fail closed: a non-loopback bind without any auth method would
    // expose the agent (PTY terminal, provider keys, MCP installs)
    // to the network. Refuse to start (exit 2) unless the operator
    // passes the explicit --insecure-no-auth override.
    let insecure_no_auth = flags.web.insecure_no_auth;
    if !addr.ip().is_loopback() && !has_auth && !insecure_no_auth {
        eprintln!(
            "REFUSED: primecortex web would bind {addr} (not loopback) with no authentication \
             configured. Set PRIMECORTEX_WEB_TOKEN (or PRIMECORTEX_ADMIN_USER/PASSWORD_HASH, \
             or OIDC) to require authentication, bind 127.0.0.1 instead, or pass \
             --insecure-no-auth to override explicitly (unsafe: anyone who can reach the \
             port gets full agent access)."
        );
        std::process::exit(2);
    }
    if !addr.ip().is_loopback() && !has_auth {
        eprintln!(
            "WARNING: --insecure-no-auth is set and no authentication is configured — \
             primecortex web binds {addr} (NOT loopback) and EVERYONE who can reach it \
             can use the agent with full tool access. This is unsafe; set \
             PRIMECORTEX_WEB_TOKEN."
        );
    }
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
        .with_memory(memory)
        .with_skills_dir(skills_root)
        .with_schedules(Arc::new(open_job_registry(&dir)?))
        .with_delegation_depth(depth)
        .with_subagents_manager(subagents_mgr)
        .with_app_gate(Arc::clone(&app_gate))
        .with_inbox(inbox_store)
        .with_team_sync(team_sync_store)
        .with_remote_hub(remote_hub)
        .with_auth(auth_mgr)
        .with_bind_addr(addr),
    );
    if !addr.ip().is_loopback() {
        eprintln!(
            "WARNING: primecortex web binds {addr} (NOT loopback). Anyone who can reach it can use the agent \
             (gated tools via the approval flow). Set PRIMECORTEX_WEB_TOKEN and/or put a TLS reverse proxy in front — \
             this binary serves plain HTTP only."
        );
    }
    if !has_auth {
        eprintln!(
            "WARNING: no web authentication is configured — the web API is open to anyone who can reach {addr} \
             (loopback containment only). Set PRIMECORTEX_WEB_TOKEN to gate /api and /v1 with a Bearer token."
        );
    } else {
        eprintln!("primecortex web: authentication gate on");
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
