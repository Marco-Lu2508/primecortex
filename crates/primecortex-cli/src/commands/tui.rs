//! `tui` subcommand: crossterm event mapping and the terminal UI loop.

use super::*;

// ---------------------------------------------------------------------------
// TUI command (`primecortex tui`)
// ---------------------------------------------------------------------------

/// Map a crossterm key event to the pure reducer's [`TuiKey`].
/// Returns `None` for events the TUI ignores (releases, modifiers,
/// mouse, paste, resize — resize is handled by ratatui itself).
pub(crate) fn map_crossterm_key(key: crossterm::event::KeyEvent) -> Option<TuiKey> {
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
pub(crate) fn map_crossterm_mouse(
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
pub(crate) async fn cmd_tui(args: &[String]) -> anyhow::Result<()> {
    // Browser cleanup on command end (normal, error, panic unwind);
    // lives for the whole TUI session, dropped when cmd_tui returns.
    // (The resume-failure process-exit below runs before any browser
    // can be opened, so no session can outlive it.)
    let _browser_guard = BrowserCleanupGuard;
    use crossterm::event::{Event, EventStream};
    use crossterm::execute;
    use crossterm::terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    };
    use futures::StreamExt;
    use std::io::IsTerminal;

    let flags = parse_flags(args)?;
    // CLI-11: a present-but-unparseable positional session id is a
    // usage error (exit 2) — checked before the TTY probe so scripts
    // see the same verdict headless.
    let resume_id = positional_session_id_or_usage(&flags, "tui");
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
    // (same convention as `repl`; validated above).
    let mut initial_session: Option<Session> = None;
    let mut initial_history: Vec<Message> = Vec::new();
    if let Some(id) = resume_id {
        match store.resume(id) {
            Ok((session, messages)) => {
                initial_session = Some(session);
                initial_history = messages;
            }
            Err(e) => {
                eprintln!("error: could not resume {id}: {e}");
                std::process::exit(1);
            }
        }
    }

    let profile = if flags.agent.profile.is_some() || env_nonempty("PRIMECORTEX_PROFILE").is_some()
    {
        profile_or_exit2(&flags)
    } else {
        HarnessProfile::Smart
    };
    let reasoning = flags_agent_config(&flags).reasoning_effort;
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
    let approve_all_flag = flags.agent.approve_all;
    let deny_gated_flag = flags.agent.deny_gated;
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
    let fake_requested = flags.common.fake;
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
            // The skill registry stays: user skills are capabilities,
            // not learning output, and inject independent of the
            // learning opt-in (G1).
            if learning_disabled() {
                agent_cfg.reflections = None;
                agent_cfg.reflector_provider = None;
                agent_cfg.side_provider = None;
                agent_cfg.playbook = None;
                agent_cfg.profile_store = None;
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
