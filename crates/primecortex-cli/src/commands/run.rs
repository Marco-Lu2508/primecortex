//! `run` subcommand plus the shared agent/session construction helpers
//! (`new_session`, `PersistingSink`, `build_agent`, `print_turn`).

use super::*;

// ---------------------------------------------------------------------------
// Session agent construction (persistence via with_sink)
// ---------------------------------------------------------------------------

/// Session identity used by the sink: title derives from the first user
/// message once known; until then `None`.
pub(crate) fn new_session(provider: &Arc<dyn Provider>, cwd: &str) -> Session {
    Session::new_draft(provider.slug(), provider.default_model(), cwd)
}

pub(crate) struct PersistingSink {
    pub(crate) store: Arc<SessionStore>,
    pub(crate) session: Session,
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

pub(crate) fn build_agent(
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
    let reviewer_for_auto = Arc::clone(&reviewer);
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
    let sync_approver =
        approver_for_with_remember(flags.approve_all, flags.deny_gated, Some(data.clone()));
    let registry_for_auto = Arc::clone(&tools);
    let fallback_sync = Arc::clone(&sync_approver);
    let mut agent = Agent::new(provider, tools, agent_cfg)
        .with_subagents()
        .with_sink(sink)
        .with_approver(sync_approver);
    // Conservative auto-review (T17A-9, opt-in): model verdicts
    // may auto-allow confirmed non-mutating tools only; mutating
    // tools / errors / timeouts / garbage escalate to the sync
    // approver above. Attached before the codemode gate so inner
    // calls get the same conservatism.
    if primecortex_cli::auto_review::auto_review_enabled(flags.auto_review) {
        let fallback: primecortex_core::SharedAsyncApprover = Arc::new(
            primecortex_cli::auto_review::SyncApproverAdapter(fallback_sync),
        );
        agent = agent.with_async_approver(Arc::new(
            primecortex_cli::auto_review::AutoReviewApprover::new(
                reviewer_for_auto,
                fallback,
                registry_for_auto,
            ),
        ));
    }
    if let Ok(hooks_cfg) =
        primecortex_core::HooksConfig::load_default(Some(&data), Some(Path::new(&session.cwd)))
        && !hooks_cfg.hooks.is_empty()
    {
        agent = agent.with_hooks(Arc::new(primecortex_core::CompositeHooks::new(vec![
            Arc::new(primecortex_core::RedactingHook),
            Arc::new(primecortex_core::ConfigHooks::new(hooks_cfg)),
        ])));
    }
    // Code Mode gate (finding A3): inner codemode.execute calls run
    // through this agent's rules/guardrails/hooks/approvers. After
    // hooks+approver above so the gate captures the real pipeline.
    let agent = attach_codemode_gate(agent, &session.id.to_string());
    // Compaction service (token budget) attaches here so run/repl share
    // it; TUI/ACP attach the same way at their construction sites.
    match build_compactor(flags) {
        Some(compactor) => agent.with_compactor(compactor),
        None => agent,
    }
}

pub(crate) fn print_turn(out: &primecortex_core::TurnOutcome) {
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
// Commands
// ---------------------------------------------------------------------------

pub(crate) async fn cmd_run(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    // `--mode` validated before anything runs: unknown values
    // exit 2 naming the flag (T17A-4).
    let mode = match resolve_run_mode(flags.mode.as_deref()) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    let json_mode = mode == RunMode::Json;
    // Unknown --profile/$PRIMECORTEX_PROFILE: exit 2 with the list.
    let profile = profile_or_exit2(&flags);
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex run [--cwd DIR] [--model M] [--reasoning E] [--profile rich|smart|minimal|bash-only|plan] [--mode text|json] [--approve-all|--deny-gated] [--auto-review] [--data-dir DIR] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD] \"<prompt>\""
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
    // JSON mode: stream turn events as JSONL on stdout. Text
    // mode attaches no observer, so its output is unchanged.
    let agent = if json_mode {
        agent
            .with_observer(Arc::new(JsonRunObserver::new()) as primecortex_core::SharedTurnObserver)
    } else {
        agent
    };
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
        // Exit codes stay honest: budget stop / failed gate are not
        // success. Completed without a gate still exits 0 (the run
        // itself finished cleanly; the gate line above says so).
        let gate_failed = matches!(
            out.gate,
            primecortex_orchestrate::GateOutcome::Failed { .. }
        );
        if json_mode {
            print_json_done_autonomous(out.completed(), gate_failed, &session.id.to_string());
        } else {
            if !out.last_text.is_empty() {
                println!("{}", out.last_text);
            }
            print_autonomous(&out);
            println!("session: {}", session.id);
        }
        if !out.completed() || gate_failed {
            std::process::exit(1);
        }
        return Ok(());
    }
    match agent.run_turn(&mut history, prompt, &ctx).await {
        Ok(out) => {
            if json_mode {
                print_json_done(&out, &session.id.to_string());
            } else {
                print_turn(&out);
                println!("session: {}", session.id);
            }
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
