//! Router assembly (UI shell + `/api/*` + OpenAI-compatible surface,
//! token-gated) and server startup.

use super::routes::*;
use super::*;

/// Build the full router (UI + API + OpenAI-compat).
pub fn router(state: Arc<WebState>) -> Router {
    let api = Router::new()
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            get(get_session)
                .patch(rename_session)
                .delete(delete_session),
        )
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/compact", post(compact_session))
        .route("/api/sessions/{id}/chat", post(chat))
        .route("/api/sessions/{id}/stream", get(attach_session_stream))
        .route("/api/sessions/{id}/cancel", post(cancel_session_turn))
        .route("/api/sessions/{id}/approve", post(approve))
        .route("/api/subagents", get(list_subagents))
        .route("/api/subagents/{id}/steer", post(steer_subagent))
        .route(
            "/api/subagents/{id}/continue",
            post(continue_subagent_handler),
        )
        .route("/api/subagents/{id}/stop", post(stop_subagent_handler))
        .route("/api/agents", get(list_agents))
        .route("/api/mentions", get(list_mentions))
        .route(
            "/api/delegations",
            get(list_delegations).post(create_delegation),
        )
        .route(
            "/api/delegations/{id}",
            get(get_delegation).delete(cancel_delegation),
        )
        .route(
            "/api/assistants",
            get(list_assistants).post(upsert_assistant),
        )
        .route("/api/assistants/{name}", delete(delete_assistant))
        .route("/api/background", get(background_status))
        .route("/api/remote/pair/start", post(pair_start))
        .route("/api/remote/pair/complete", post(pair_complete))
        .route("/api/remote/devices", get(list_devices))
        .route("/api/remote/devices/{id}", delete(revoke_device))
        .route("/api/sessions/{id}/remote-stream", get(remote_stream))
        .route("/api/sessions/{id}/steer", post(steer_session))
        .route("/api/sessions/{id}/otel", get(export_session_otel))
        .route("/api/audit", get(list_audit))
        .route(
            "/api/audit/verify",
            get(control_plane::audit_verify_handler),
        )
        .route(
            "/api/control-plane",
            get(control_plane::control_plane_handler),
        )
        .route(
            "/api/supervisor/bottlenecks",
            get(control_plane::supervisor_handler),
        )
        .route("/api/health/watchdog", get(control_plane::watchdog_handler))
        .route("/api/perception", get(control_plane::perception_handler))
        .route("/api/tools", get(control_plane::tools_list_handler))
        .route("/api/dlq", get(dlq_api::list_dlq_handler))
        .route("/api/dlq/{key}/retry", post(dlq_api::retry_dlq_handler))
        .route(
            "/api/contacts",
            get(contacts_api::list_contacts_handler).post(contacts_api::upsert_contact_handler),
        )
        .route(
            "/api/contacts/{id}",
            delete(contacts_api::delete_contact_handler),
        )
        .route(
            "/api/comms/evaluate",
            post(contacts_api::evaluate_comms_handler),
        )
        .route(
            "/api/v2/tasks",
            get(v2_api::list_tasks_handler).post(v2_api::enqueue_task_handler),
        )
        .route("/api/v2/tasks/claim", post(v2_api::claim_task_handler))
        .route(
            "/api/v2/tasks/{id}/complete",
            post(v2_api::complete_task_handler),
        )
        .route("/api/v2/tasks/{id}/fail", post(v2_api::fail_task_handler))
        .route("/api/v2/dlp/scan", post(v2_api::dlp_scan_handler))
        .route(
            "/api/v2/finance/reconcile",
            post(v2_api::finance_reconcile_handler),
        )
        .route(
            "/api/v2/versions",
            get(v2_api::list_version_keys_handler).post(v2_api::commit_version_handler),
        )
        .route(
            "/api/v2/versions/{key}",
            get(v2_api::version_history_handler),
        )
        .route(
            "/api/v2/versions/{key}/rollback",
            post(v2_api::rollback_version_handler),
        )
        .route("/api/v2/rbac/check", post(v2_api::rbac_check_handler))
        .route("/api/v2/forget", post(v2_api::forget_topic_handler))
        .route(
            "/api/v2/meetings/extract",
            post(v2_api::meeting_extract_handler),
        )
        .route(
            "/api/v2/daemon/proactive",
            get(v2_api::daemon_proactive_handler),
        )
        .route("/api/v2/export/csv", post(v2_api::export_csv_handler))
        .route("/api/v2/caldav/report", post(v2_api::caldav_report_handler))
        .route(
            "/api/v2/email/parse-alias",
            post(v2_api::email_alias_handler),
        )
        .route("/api/v2/calls/start", post(v2_api::call_start_handler))
        .route("/api/v2/vector/search", post(v2_api::vector_search_handler))
        .route("/metrics", get(metrics::metrics_handler))
        .route("/api/teams", get(list_teams).post(upsert_team))
        .route("/api/teams/{name}/run", post(run_team_handler))
        .route("/api/routines", get(list_routines).post(upsert_routine))
        .route("/api/plugins", get(list_plugins).post(manage_plugins))
        .route("/api/providers", get(list_providers))
        .route("/api/providers/sync", post(sync_models_dev_handler))
        .route(
            "/api/providers/{id}/discover",
            post(discover_provider_models_handler),
        )
        .route("/api/providers/oauth/start", post(oauth_start_handler))
        .route(
            "/api/providers/oauth/exchange",
            post(oauth_exchange_handler),
        )
        .route(
            "/api/providers/oauth/{id}",
            delete(oauth_disconnect_handler),
        )
        .route("/api/providers/connect", post(connect_provider))
        .route("/api/providers/custom", post(save_custom_provider))
        .route("/api/providers/use", post(use_provider))
        .route(
            "/api/providers/{id}/models",
            get(fetch_provider_models).post(update_provider_models_handler),
        )
        .route("/api/vault/notes", get(list_vault_notes_handler))
        .route("/api/vault/note", post(save_vault_note_handler))
        .route("/api/vault/edge", post(save_vault_edge_handler))
        .route("/api/vault/search", get(search_vault_handler))
        .route("/api/vault/remote", post(attach_vault_remote_handler))
        .route("/api/vault/sync", post(sync_vault_handler))
        .route(
            "/api/terminal/sessions",
            get(list_terminal_sessions_handler),
        )
        .route("/api/terminal/open", post(open_terminal_session_handler))
        .route("/api/terminal/write", post(write_terminal_session_handler))
        .route("/api/terminal/read", post(read_terminal_session_handler))
        .route(
            "/api/terminal/resize",
            post(resize_terminal_session_handler),
        )
        .route("/api/terminal/ws/{id}", get(ws_terminal_handler))
        .route("/api/terminal/{id}", delete(kill_terminal_session_handler))
        .route("/api/browser/sessions", get(list_browser_sessions_handler))
        .route("/api/browser/history", get(history_handler))
        .route("/api/browser/history/delete", post(history_delete_handler))
        .route("/api/browser/history/clear", post(history_clear_handler))
        .route("/api/browser/data", get(browser_data_handler))
        .route("/api/browser/settings", post(browser_settings_handler))
        .route(
            "/api/browser/permissions/site",
            post(browser_site_perm_handler),
        )
        .route("/api/browser/takeover", post(browser_takeover_handler))
        .route(
            "/api/browser/annotate",
            post(browser_annotate_handler).get(browser_annotate_result_handler),
        )
        .route(
            "/api/browser/annotate/script",
            get(browser_annotate_script_handler),
        )
        .route(
            "/api/browser/permissions/pending",
            get(browser_perm_pending_handler),
        )
        .route("/api/browser/history/record", post(history_record_handler))
        .route("/api/browser/site-tools", get(site_tools_list_handler))
        .route("/api/browser/site-tools/call", post(site_tool_call_handler))
        .route("/api/browser/open", post(open_browser_session_handler))
        .route("/api/browser/navigate", post(navigate_browser_handler))
        .route("/api/browser/action", post(action_browser_handler))
        .route("/api/browser/frame/{id}", get(frame_browser_handler))
        .route("/api/browser/mouse", post(mouse_browser_handler))
        .route("/api/browser/key", post(key_browser_handler))
        .route("/api/browser/ws/{id}", get(ws_browser_handler))
        .route("/api/browser/tabs/{id}", get(list_browser_tabs_handler))
        .route("/api/browser/tab/new", post(new_browser_tab_handler))
        .route("/api/browser/tab/switch", post(switch_browser_tab_handler))
        .route("/api/browser/tab/close", post(close_browser_tab_handler))
        .route("/api/browser/{id}", delete(close_browser_session_handler))
        .route("/api/live/config", get(live::get_live_config_handler))
        .route("/api/live/ticket", post(live::issue_live_ticket_handler))
        .route("/api/live/ws", get(live::ws_live_handler))
        .route(
            "/api/media/artifacts/{session_id}/{filename}",
            get(media_api::get_media_artifact_handler),
        )
        .route(
            "/api/media/config",
            get(media_api::get_media_config_handler).post(media_api::set_media_config_handler),
        )
        .route("/api/proactive", get(proactive_api::get_proactive_handler))
        .route(
            "/api/proactive/config",
            post(proactive_api::set_proactive_config_handler),
        )
        .route(
            "/api/proactive/responsibilities",
            post(proactive_api::upsert_responsibility_handler),
        )
        .route(
            "/api/proactive/responsibilities/{id}",
            delete(proactive_api::delete_responsibility_handler),
        )
        .route(
            "/api/proactive/cards/{id}/action",
            post(proactive_api::card_action_handler),
        )
        .route(
            "/api/proactive/run-now",
            post(proactive_api::run_proactive_now_handler),
        )
        .route(
            "/api/proactive/event/{id}",
            post(proactive_events::trigger_proactive_event_handler),
        )
        .route(
            "/api/loops",
            get(loops_api::list_loops_handler).post(loops_api::upsert_loop_handler),
        )
        .route("/api/loops/{id}", delete(loops_api::delete_loop_handler))
        .route(
            "/api/loops/{id}/event",
            post(loops_api::append_loop_event_handler),
        )
        .route(
            "/api/loops/{id}/status",
            post(loops_api::set_loop_status_handler),
        )
        .route(
            "/api/settings",
            get(settings_api::get_settings_handler).post(settings_api::set_settings_handler),
        )
        .route("/api/settings/theme", post(settings_api::set_theme_handler))
        .route(
            "/api/settings/computer-use/apps",
            get(settings_api::list_allowed_apps_handler).delete(settings_api::revoke_app_handler),
        )
        .route(
            "/api/settings/skydive/reset-memory",
            post(settings_api::reset_skydive_memory_handler),
        )
        .route(
            "/api/settings/reset",
            post(settings_api::reset_settings_handler),
        )
        .route(
            "/api/harness",
            get(get_harness_config_handler).post(set_harness_config_handler),
        )
        .route(
            "/api/approval-mode",
            get(get_approval_mode_handler).post(set_approval_mode_handler),
        )
        .route("/api/plugins/native", get(list_native_plugins_handler))
        .route(
            "/api/plugins/native/{id}",
            post(update_native_plugin_handler),
        )
        .route(
            "/api/plugins/native/{id}/test",
            post(test_native_plugin_handler),
        )
        .route(
            "/api/plugins/oauth/families",
            get(list_plugin_oauth_families_handler),
        )
        .route(
            "/api/plugins/oauth/app/{family}",
            post(save_plugin_oauth_app_handler),
        )
        .route(
            "/api/plugins/oauth/{id}/start",
            post(start_plugin_oauth_handler),
        )
        .route(
            "/api/inbox",
            get(list_inbox_handler).post(push_inbox_handler),
        )
        .route("/api/inbox/stream", get(inbox_stream_handler))
        .route("/api/inbox/read-all", post(read_all_inbox_handler))
        .route("/api/inbox/{id}/read", post(read_inbox_item_handler))
        .route("/api/inbox/{id}", delete(delete_inbox_item_handler))
        .route("/api/attachments/{id}", get(download_attachment_handler))
        .route("/api/team/status", get(team_status_handler))
        .route("/api/team/config", post(team_config_handler))
        .route(
            "/api/team/knowledge",
            get(team_knowledge_get_handler).post(team_knowledge_post_handler),
        )
        .route("/api/team/sync", post(team_sync_now_handler))
        .route("/api/team/search", get(team_search_handler))
        .route(
            "/api/plugins/native/github/device/start",
            post(github_device_start_handler),
        )
        .route(
            "/api/plugins/native/github/device/poll",
            post(github_device_poll_handler),
        )
        .route(
            "/api/canvas",
            get(list_canvas_handler).post(upsert_canvas_handler),
        )
        // WEB-4: canvas artifact reads sit behind the same token
        // gate as `/api/canvas` (the iframe rides on the
        // already-authenticated page and sends the session cookie).
        .route("/ui/canvas/{id}", get(get_canvas_artifact_handler))
        .route("/api/mcp", get(list_mcp_handler))
        .route("/api/mcp/install", post(install_mcp_preset_handler))
        .route("/api/mcp/add", post(add_custom_mcp_handler))
        .route("/api/mcp/{name}", delete(remove_mcp_handler))
        .route(
            "/api/github",
            get(get_github_status).delete(disconnect_github_handler),
        )
        .route("/api/github/connect", post(connect_github_handler))
        .route("/api/workspace/files", get(workspace_files_handler))
        .route("/api/workspace/file", get(read_workspace_file))
        .route("/api/workspace/diff", get(workspace_diff_handler))
        .route("/api/memory", get(list_memory).post(add_memory))
        .route("/api/memory/graph", get(get_memory_graph))
        .route(
            "/api/memory/learn",
            get(super::learning::learning_status).post(super::learning::learn_from_old_chats),
        )
        .route("/api/memory/link", post(link_memory_nodes))
        .route("/api/memory/{id}", delete(delete_memory))
        .route("/api/skills", get(list_skills).post(save_skill))
        .route(
            "/api/skills/catalog",
            get(list_skills_catalog).post(install_skill_template),
        )
        .route("/api/skills/{name}", get(get_skill))
        .route("/api/schedules", get(list_schedules).post(create_schedule))
        .route("/api/schedules/{id}/toggle", post(toggle_schedule))
        .route("/api/schedules/{id}", delete(delete_schedule))
        .route("/api/rules", get(get_rules).post(save_rules))
        .route("/v1/models", get(openai_models))
        .route("/v1/chat/completions", post(openai_chat_completions))
        .route("/a2a", post(a2a_rpc_handler))
        .route("/api/ws-ticket", post(ratelimit::ws_ticket_handler))
        .route("/api/auth/step-up", post(auth::auth_step_up_handler))
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate));
    // Upload/media payloads carry base64 bodies: explicit larger
    // limit (64 MiB transport; the decoded-size cap is enforced in
    // the handlers before/at decode time).
    let uploads = Router::new()
        .route("/api/attachments", post(upload_attachment_handler))
        .route("/api/media/tts", post(media_api::post_media_tts_handler))
        .route("/api/media/stt", post(media_api::post_media_stt_handler))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate));
    // Webhook bodies are HMAC-authenticated small JSON payloads.
    let webhooks = Router::new()
        .route("/api/webhooks/{id}", post(trigger_webhook))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024));
    Router::new()
        .route("/health", get(health))
        .route("/", get(index))
        .route(
            "/control-plane",
            get(control_plane_ui::control_plane_page_handler),
        )
        .route("/favicon.svg", get(favicon_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route("/ui/{*asset}", get(ui_asset))
        .route(
            "/api/plugins/oauth/callback",
            get(plugin_oauth_callback_handler),
        )
        .route("/.well-known/agent.json", get(a2a_agent_card))
        .route("/api/auth/me", get(auth::auth_me_handler))
        .route("/api/auth/login", post(auth::auth_login_handler))
        .route("/api/auth/logout", post(auth::auth_logout_handler))
        .route("/api/auth/oidc/start", get(auth::auth_oidc_start_handler))
        .route(
            "/api/auth/oidc/callback",
            get(auth::auth_oidc_callback_handler),
        )
        .merge(api)
        .merge(uploads)
        .merge(webhooks)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security::request_timeout,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security::origin_check,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security::host_check,
        ))
        .layer(middleware::from_fn(security::security_headers))
        .with_state(state)
}

/// Resolves when the process is asked to stop.
async fn stop_signal() {
    // Ctrl-C, plus SIGTERM on Unix so service stops (systemd,
    // containers) also run the graceful path below instead of
    // killing the process with browser sessions still open.
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Resolves when stdin closes: the desktop app holds the other end, so
/// this also fires when the app crashes. Open connections (the UI's
/// event streams) must not keep the backend alive, hence the deadline.
async fn parent_gone() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = tx.send(());
    });
    let _ = rx.await;
    tokio::spawn(async {
        primecortex_tools::close_all_browser_sessions().await;
        std::process::exit(0);
    });
}

/// Bind + serve until the process is killed (production path).
pub async fn serve(state: Arc<WebState>, addr: SocketAddr) -> Result<(), String> {
    // Proactive ticker: exactly one 60 s task, spawned here when a
    // persistent store is attached and proactive mode is enabled
    // (no-op otherwise; the config API can start it later).
    super::proactive_api::ensure_proactive_ticker(&state);
    // Background auto-sync loop for multi-container Team Knowledge Base (pulls teammate
    // changes every 30s and pushes proactive Inbox notifications on new remote updates).
    if let Some(ts) = state.team_sync.clone() {
        let inbox_bg = Arc::clone(&state.inbox);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.tick().await;
            loop {
                interval.tick().await;
                let st = ts.status();
                if !st.auto_sync || (st.hub_url.is_none() && st.peers.is_empty()) {
                    continue;
                }
                let before_ts = st.last_sync_unix;
                let report = ts.sync_with_peers().await;
                if report.pulled > 0 {
                    let fresh = ts.list_since(before_ts, 5);
                    for item in fresh {
                        if item.node_id != st.node_id {
                            let _ = inbox_bg.push(
                                format!("[Team · {}] {}", item.author, item.title),
                                item.body.clone(),
                                "info",
                                "team",
                                Some(format!("Show team update '{}'", item.title)),
                                None,
                            );
                        }
                    }
                }
            }
        });
    }

    // Background auto-refresh of models.dev catalog if missing or older than 24h
    // so new models appear automatically without blocking startup.
    if std::env::var("PRIMECORTEX_OFFLINE").as_deref() != Ok("1")
        && !std::env::var("PRIMECORTEX_AIR_GAPPED")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        && let Some(dir) = state.data_dir.clone()
    {
        let cached = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let synced = u64::try_from(cached.synced_at_unix).unwrap_or(0);
        if synced == 0 || now.saturating_sub(synced) > 86_400 {
            tokio::spawn(async move {
                let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned()
                    });
                let _ =
                    primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
                        .await;
            });
        }
    }
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    let result = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        if std::env::var("PRIMECORTEX_EXIT_WITH_PARENT").as_deref() == Ok("1") {
            tokio::select! {
                () = stop_signal() => {}
                () = parent_gone() => {}
            }
        } else {
            stop_signal().await;
        }
    })
    .await
    .map_err(|e| format!("serve: {e}"));
    // Server end (graceful stop or serve error): close every
    // browser session it opened — process trees killed, ephemeral
    // profile dirs removed — instead of orphaning Chromium on
    // init when this process exits.
    primecortex_tools::close_all_browser_sessions().await;
    result
}
