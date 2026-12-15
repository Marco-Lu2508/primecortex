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
