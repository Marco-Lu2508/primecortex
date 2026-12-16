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

/// Resolve the session a `run` invocation continues (W6 T49):
/// an explicit `--session <id>` wins, then `--continue` (newest
/// session for `run_cwd`), else a fresh draft. The returned
/// history is the REPL restore path (`store.resume`), so
/// compaction/truncation and token budgets apply to it exactly as
/// in an interactive resume. Unknown ids and an empty store are
/// loud errors naming the flag — never a silent fresh session
/// (the old `run --session` behaviour probed as three distinct
/// ids for three invocations). `provider`/`run_cwd` seed only the
/// fresh draft.
pub(crate) fn resolve_run_session(
    store: &SessionStore,
    requested: Option<&str>,
    continue_latest: bool,
    run_cwd: &str,
    fresh_provider: &Arc<dyn Provider>,
) -> anyhow::Result<(Session, Vec<Message>)> {
    if let Some(text) = requested {
        let id = parse_session_id(text).map_err(|e| anyhow::anyhow!("--session: {e}"))?;
        return match store.resume(id) {
            Ok(found) => Ok(found),
            Err(e) => Err(anyhow::anyhow!(
                "--session {id}: no such session ({e}); run `sessions list` for ids, \
                 or omit --session to start a fresh one"
            )),
        };
    }
    if continue_latest {
        let newest = store
            .list()
            .map_err(|e| anyhow::anyhow!("--continue: {e}"))?
            .into_iter()
            .find(|s| s.cwd == run_cwd);
        return match newest {
            Some(candidate) => store
                .resume(candidate.id)
                .map_err(|e| anyhow::anyhow!("--continue: {e}")),
            None => Err(anyhow::anyhow!(
                "--continue: no session for cwd {run_cwd:?} in this data dir; \
                 run without --continue to start a fresh session"
            )),
        };
    }
    Ok((new_session(fresh_provider, run_cwd), Vec::new()))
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
        // E19: strip transient vision blobs before persisting
        // (shared helper with the web/TUI sinks).
        let clean = primecortex_cli::strip_transient_vision_blobs(history);
        self.store.save(&s, &clean)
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
    let sync_approver = approver_for_with_remember(
        flags.agent.approve_all,
        flags.agent.deny_gated,
        Some(data.clone()),
    );
    // Headless approvals (T25 item 2): when no interactive approver
    // can ask (explicit `--deny-gated`, or stdin is not a terminal),
    // attach no approver at all. The approval outcome is unchanged
    // (still denied), but the turn loop now returns the headless
    // denial text that tells the model not to retry, instead of a
    // generic not-approved error it can loop on.
    let headless_approvals = !flags.agent.approve_all
        && (flags.agent.deny_gated || !primecortex_cli::stdin_is_terminal());
    let registry_for_auto = Arc::clone(&tools);
    let fallback_sync = Arc::clone(&sync_approver);
    let mut agent = Agent::new(provider, tools, agent_cfg)
        .with_subagents()
        .with_sink(sink)
        // CORE-18: `@url:` expansion works in every turn built here
        // (run/repl), via the SSRF-guarded web.fetch-backed fetcher.
        .with_url_fetcher(Arc::new(WebFetchUrlFetcher));
    if !headless_approvals {
        agent = agent.with_approver(sync_approver);
    }
    // Conservative auto-review (T17A-9, opt-in): model verdicts
    // may auto-allow confirmed non-mutating tools only; mutating
    // tools / errors / timeouts / garbage escalate to the sync
    // approver above. Attached before the codemode gate so inner
    // calls get the same conservatism.
    if primecortex_cli::auto_review::auto_review_enabled(flags.agent.auto_review) {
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

/// One stderr hint when a headless approval denial happened this
/// run (T25 item 2): the marker is the core loop's headless denial
/// text in a tool result. Returns the hint line when present, so
/// `run` prints it exactly once per invocation.
pub(crate) fn headless_denial_hint(history: &[Message]) -> Option<String> {
    let denied = history.iter().any(|m| {
        m.content.iter().any(|p| {
            matches!(p, ContentPart::ToolResult { content, .. }
                if content.to_string().contains("no interactive approver in this run (headless)"))
        })
    });
    denied.then(|| {
        "hint: a tool was denied because no interactive approver can ask in this run; \
         re-run with --approve-all to allow approval-gated tools"
            .to_owned()
    })
}

pub(crate) fn print_headless_denial_hint(history: &[Message]) {
    if let Some(hint) = headless_denial_hint(history) {
        eprintln!("primecortex: {hint}");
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
        println!("[loop_guard: repeated tool calls stopped the turn]");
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
    let mode = match resolve_run_mode(flags.cmd.mode.as_deref()) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    let json_mode = mode == RunMode::Json;
    // Unknown --profile/$PRIMECORTEX_PROFILE: exit 2 with the list.
    let profile = profile_or_exit2(&flags);
    if flags.common.positional.is_empty() {
        eprintln!(
            "usage: primecortex run [--cwd DIR] [--model M] [--reasoning E] [--profile rich|smart|minimal|bash-only|plan] [--mode text|json] [--session ID|--continue] [--approve-all|--deny-gated] [--auto-review] [--data-dir DIR] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD] \"<prompt>\""
        );
        std::process::exit(2);
    }
    let prompt = flags.common.positional.join("\n");
    // CORE-19: do NOT pre-expand `@`-references here. `prepare_turn`
    // expands exactly once (with the agent's fetcher, CORE-18);
    // pre-expanding rescanned fetched/file content as new references
    // and mangled the `[@file]` markers on the second pass.
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let cwd = cwd(&flags);
    // `--session`/`--continue` (W6 T49): resume the existing
    // session through the REPL restore path so this turn loads
    // its history, persists into the same id, and reports that id
    // in the `session:` / JSON `done` lines. Unknown ids exit 2
    // before any turn runs — no silent fresh session.
    let (session, mut history) = match resolve_run_session(
        &store,
        flags.cmd.session.as_deref(),
        flags.cmd.continue_session,
        &cwd,
        &provider,
    ) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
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
    // Browser sessions this run opens (global registry) must be
    // closed when the command ends — see BrowserCleanupGuard.
    // Every process-exit path below closes explicitly first.
    let _browser_guard = BrowserCleanupGuard;
    // `history` carries the resumed transcript (empty for a fresh
    // session); the turn appends to it and the sink persists the
    // whole history under the same session id.
    if flags.agent.autonomous {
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
            primecortex_tools::close_all_browser_sessions().await;
            std::process::exit(2);
        }
        let out = primecortex_orchestrate::run_autonomous(
            &agent,
            &mut history,
            goals,
            &ctx,
            flags_autonomous_budget(&flags),
            flags.agent.gate_cmd.clone(),
        )
        .await;
        print_headless_denial_hint(&history);
        // Exit codes stay honest: budget stop / failed gate are not
        // success. Completed without a gate still exits 0 (the run
        // itself finished cleanly; the gate line above says so).
        let gate_failed = matches!(
            out.gate,
            primecortex_orchestrate::GateOutcome::Failed { .. }
        );
        if json_mode {
            print_json_done_autonomous(
                out.completed(),
                gate_failed,
                &session.id.to_string(),
                out.turns_run,
                out.total_tokens,
            );
        } else {
            if !out.last_text.is_empty() {
                println!("{}", out.last_text);
            }
            print_autonomous(&out);
            println!("session: {}", session.id);
        }
        primecortex_tools::close_all_browser_sessions().await;
        if !out.completed() || gate_failed {
            std::process::exit(1);
        }
        return Ok(());
    }
    match agent.run_turn(&mut history, prompt, &ctx).await {
        Ok(out) => {
            print_headless_denial_hint(&history);
            if json_mode {
                print_json_done(&out, &session.id.to_string());
            } else {
                print_turn(&out);
                println!("session: {}", session.id);
            }
            // Honest exit codes: a loop-guard abort or a quiet stop
            // is not a successful run (repl keeps the session alive;
            // one-shot `run` reports the failure to the caller).
            primecortex_tools::close_all_browser_sessions().await;
            if out.loop_guard_stopped || out.quiet_stop {
                std::process::exit(1);
            }
            Ok(())
        }
        Err(e) => {
            // CLI-5: JSON mode gets a terminal `error` line on
            // stdout (the stderr line stays for humans).
            if json_mode {
                print_json_error(&e.to_string(), &session.id.to_string());
            }
            eprintln!("error: {e}");
            primecortex_tools::close_all_browser_sessions().await;
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod headless_hint_tests {
    use super::*;

    fn tool_history(content: serde_json::Value) -> Vec<Message> {
        vec![
            Message::user("run it"),
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "shell.run".into(),
                    content,
                    is_error: true,
                }],
            },
        ]
    }

    #[test]
    fn hint_names_approve_all_once_for_headless_denial() {
        // The core loop's headless denial text in a tool result
        // yields exactly one hint naming --approve-all.
        let history = tool_history(serde_json::json!({
            "error": "denied: no interactive approver in this run (headless); \
                      do not retry this tool"
        }));
        let hint = headless_denial_hint(&history).expect("hint for headless denial");
        assert!(hint.contains("--approve-all"), "{hint}");
        // Clean / unrelated histories stay silent.
        assert!(headless_denial_hint(&tool_history(serde_json::json!({"ok": true}))).is_none());
        assert!(headless_denial_hint(&[Message::user("hi")]).is_none());
    }
}
