//! Messaging gateway subcommands: telegram, discord, slack,
//! nextcloud-talk, whatsapp, and handoff.

use super::*;

/// Gateway `--approve-all` guard (C9): tool execution for remote
/// chat senders requires the explicit `--i-understand-remote-exec`
/// acknowledgement, and the effective allowlist is always printed so
/// the operator sees exactly who can drive the agent. Returns a
/// hard error (refuse to start) when the acknowledgement is missing.
pub(crate) fn gateway_approve_all_gate(
    cmd: &str,
    flags: &Flags,
    allowlist_summary: &str,
) -> anyhow::Result<()> {
    if flags.agent.approve_all && !flags.web.i_understand_remote_exec {
        anyhow::bail!(
            "{cmd}: --approve-all gives every allowlisted chat sender tool execution; \
             pass --i-understand-remote-exec to acknowledge remote execution (allowlist: {allowlist_summary})"
        );
    }
    eprintln!("{cmd}: allowlist: {allowlist_summary}");
    if flags.agent.approve_all {
        eprintln!(
            "{cmd}: WARNING --approve-all is set: allowlisted senders can execute tools without \
             per-call approval (allowlist: {allowlist_summary})"
        );
    }
    Ok(())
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
pub(crate) async fn cmd_telegram(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    // Gate first, before any store/provider setup: no allowlist, no
    // start (no silent open mode). Token next, also env-only.
    let allowlist = primecortex_cli::telegram::parse_allowlist(
        env_nonempty("PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    // WEB-3: optional user-level allowlist. Without it, private
    // chats pass on chat id alone and group chats are refused by
    // the gateway; with it, every sender's user id must be listed.
    let user_allowlist = primecortex_cli::telegram::parse_user_allowlist(
        env_nonempty("PRIMECORTEX_TELEGRAM_ALLOWED_USER_IDS").as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let token =
        primecortex_cli::telegram::bot_token_from_env().map_err(|e| anyhow::anyhow!("{e}"))?;
    if flags.web.allow_any_sender {
        anyhow::bail!(
            "telegram: --allow-any-sender is not supported (PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS must list explicit chat ids)"
        );
    }
    let summary = format!(
        "chats={} users={}",
        allowlist
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(","),
        if user_allowlist.is_empty() {
            "(none — private chats only, groups refused)".to_owned()
        } else {
            user_allowlist
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        }
    );
    gateway_approve_all_gate("telegram", &flags, &summary)?;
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
    let mut cfg = primecortex_cli::telegram::GatewayConfig::new(allowlist, dir);
    cfg.user_allowlist = user_allowlist;
    primecortex_cli::telegram::run_gateway(cfg, client, driver).await
}

pub(crate) fn build_gateway_driver(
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

pub(crate) async fn cmd_discord(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist_gated(
        env_nonempty("PRIMECORTEX_DISCORD_ALLOWED_CHANNELS").as_deref(),
        flags.web.allow_any_sender,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let user_allowlist = match env_nonempty("PRIMECORTEX_DISCORD_ALLOWED_USERS") {
        Some(raw) => Some(
            primecortex_cli::gateways::parse_allowlist_gated(
                Some(&raw),
                flags.web.allow_any_sender,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        ),
        None => None,
    };
    if primecortex_cli::gateways::is_wildcard_allowlist(&allowlist) {
        eprintln!(
            "discord: WARNING --allow-any-sender with '*' allowlist: ANY channel can drive this bot"
        );
    }
    gateway_approve_all_gate("discord", &flags, &allowlist.describe())?;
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
        user_allowlist,
        ws_url: env_nonempty("PRIMECORTEX_DISCORD_WS_URL")
            .unwrap_or_else(|| primecortex_cli::gateways::discord::DEFAULT_DISCORD_WS.to_owned()),
        api_base: env_nonempty("PRIMECORTEX_DISCORD_API_BASE")
            .unwrap_or_else(|| primecortex_cli::gateways::discord::DEFAULT_DISCORD_API.to_owned()),
        max_events: u64::MAX,
        limits: primecortex_cli::gateways::GatewayLimits::new(),
    };
    primecortex_cli::gateways::discord::run_discord_gateway(cfg, driver).await
}

pub(crate) async fn cmd_slack(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist_gated(
        env_nonempty("PRIMECORTEX_SLACK_ALLOWED_CHANNELS").as_deref(),
        flags.web.allow_any_sender,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let user_allowlist = match env_nonempty("PRIMECORTEX_SLACK_ALLOWED_USERS") {
        Some(raw) => Some(
            primecortex_cli::gateways::parse_allowlist_gated(
                Some(&raw),
                flags.web.allow_any_sender,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        ),
        None => None,
    };
    if primecortex_cli::gateways::is_wildcard_allowlist(&allowlist) {
        eprintln!(
            "slack: WARNING --allow-any-sender with '*' allowlist: ANY channel can drive this bot"
        );
    }
    gateway_approve_all_gate("slack", &flags, &allowlist.describe())?;
    let bot_token = env_nonempty("PRIMECORTEX_SLACK_BOT_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_SLACK_BOT_TOKEN is unset"))?;
    let signing_secret = env_nonempty("PRIMECORTEX_SLACK_SIGNING_SECRET")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_SLACK_SIGNING_SECRET is unset"))?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let host = flags
        .web
        .host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.web.port.unwrap_or(8766);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state = primecortex_cli::gateways::slack::SlackState {
        bot_token,
        signing_secret,
        allowlist,
        user_allowlist,
        api_base: env_nonempty("PRIMECORTEX_SLACK_API_BASE")
            .unwrap_or_else(|| primecortex_cli::gateways::slack::DEFAULT_SLACK_API.to_owned()),
        http: primecortex_cli::gateways::slack::default_slack_http(),
        driver,
        limits: primecortex_cli::gateways::GatewayLimits::new(),
        replay_window_secs: primecortex_cli::gateways::slack::SlackState::REPLAY_WINDOW_SECS,
    };
    primecortex_cli::gateways::slack::run_slack_gateway(&bind, state).await
}

pub(crate) async fn cmd_nextcloud_talk(args: &[String]) -> anyhow::Result<()> {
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
    // `*` rooms/users are the any-sender opt-in: only with the flag.
    let wildcard = allowed_rooms.iter().any(|s| s == "*") || allowed_users.iter().any(|s| s == "*");
    if wildcard && !flags.web.allow_any_sender {
        anyhow::bail!(
            "nextcloud-talk: '*' in PRIMECORTEX_NEXTCLOUD_ALLOWED_ROOMS/USERS rejected: pass --allow-any-sender to open the gateway"
        );
    }
    if wildcard {
        eprintln!(
            "nextcloud-talk: WARNING --allow-any-sender with '*' allowlist: ANY room/user can drive this bot"
        );
    }
    gateway_approve_all_gate(
        "nextcloud-talk",
        &flags,
        &format!(
            "rooms={} users={}",
            allowed_rooms.join(","),
            allowed_users.join(",")
        ),
    )?;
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
    let host = flags
        .web
        .host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.web.port.unwrap_or(8768);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state =
        primecortex_cli::gateways::nextcloud_talk::NextcloudTalkState::new(cfg, driver, None);
    primecortex_cli::gateways::nextcloud_talk::run_nextcloud_talk_gateway(&bind, state).await
}

pub(crate) async fn cmd_whatsapp(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let allowlist = primecortex_cli::gateways::parse_allowlist_gated(
        env_nonempty("PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS").as_deref(),
        flags.web.allow_any_sender,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if primecortex_cli::gateways::is_wildcard_allowlist(&allowlist) {
        eprintln!(
            "whatsapp: WARNING --allow-any-sender with '*' allowlist: ANY number can drive this bot"
        );
    }
    gateway_approve_all_gate("whatsapp", &flags, &allowlist.describe())?;
    let access_token = env_nonempty("PRIMECORTEX_WHATSAPP_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_TOKEN is unset"))?;
    let phone_number_id = env_nonempty("PRIMECORTEX_WHATSAPP_PHONE_ID")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_PHONE_ID is unset"))?;
    let verify_token = env_nonempty("PRIMECORTEX_WHATSAPP_VERIFY_TOKEN")
        .ok_or_else(|| anyhow::anyhow!("PRIMECORTEX_WHATSAPP_VERIFY_TOKEN is unset"))?;
    // App secret is mandatory (C8): without it webhook POSTs cannot
    // be authenticated, so refuse to start rather than run open.
    let app_secret = env_nonempty("PRIMECORTEX_WHATSAPP_APP_SECRET").ok_or_else(|| {
        anyhow::anyhow!(
            "PRIMECORTEX_WHATSAPP_APP_SECRET is unset — refusing to start (webhook HMAC verification is mandatory)"
        )
    })?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let host = flags
        .web
        .host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = flags.web.port.unwrap_or(8767);
    let bind = format!("{host}:{port}");
    let driver = build_gateway_driver(flags, &dir, tools, provider, store);
    let state = primecortex_cli::gateways::whatsapp::WhatsAppState {
        access_token,
        phone_number_id,
        verify_token,
        app_secret,
        allowlist,
        api_base: env_nonempty("PRIMECORTEX_WHATSAPP_API_BASE").unwrap_or_else(|| {
            primecortex_cli::gateways::whatsapp::DEFAULT_WHATSAPP_API.to_owned()
        }),
        http: primecortex_cli::gateways::whatsapp::default_whatsapp_http(),
        driver,
        limits: primecortex_cli::gateways::GatewayLimits::new(),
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
pub(crate) async fn cmd_handoff(args: &[String]) -> anyhow::Result<()> {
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
                    if flags.common.positional.is_empty() {
                        None
                    } else {
                        Some(flags.common.positional.join(" "))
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
                .common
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
            let cfg = with_self_refine(
                agent_config(flags.agent.reasoning.as_deref()),
                flags.agent.self_refine,
            );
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
                            Agent::new(Arc::clone(&provider), Arc::clone(&tools), cfg.clone())
                                // Code Mode gate (A3): inner calls run
                                // through guardrails, fail-closed here.
                                .with_codemode_gate(session.id.to_string());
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
