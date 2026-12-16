//! Slash-command parsing and dispatch (`try_slash_command`); arm
//! bodies extracted to `slash_arms`.

use super::*;

impl TuiState {
    pub(super) fn try_slash_command(&mut self) -> Option<Vec<Effect>> {
        let text = self.composer.trim().to_owned();
        let rest = text.strip_prefix('/')?;
        let (command, arg) = match rest.split_once(char::is_whitespace) {
            Some((head, tail)) => (head, tail.trim()),
            None => (rest, ""),
        };
        let run_command = |state: &mut Self| -> Vec<Effect> {
            match command {
                "help" => {
                    state.clear_composer();
                    state
                        .lines
                        .push(TranscriptLine::System(SLASH_HELP.to_owned()));
                    Vec::new()
                }
                "new" => {
                    state.clear_composer();
                    state.start_new_session();
                    vec![Effect::NewSession]
                }
                "sessions" => {
                    state.clear_composer();
                    state.focus = Focus::SessionList;
                    vec![Effect::ShowSessions]
                }
                "connect" | "providers" => {
                    state.clear_composer();
                    if !arg.is_empty()
                        && let Some(spec) = find_provider(arg)
                    {
                        state.connect_form = ConnectForm {
                            provider_id: spec.id.to_owned(),
                            provider_name: spec.name.to_owned(),
                            note: spec.note.to_owned(),
                            key_optional: spec.key_optional,
                            api_key: String::new(),
                            base_url: spec.base_url.to_owned(),
                            default_model: spec.default_model.to_owned(),
                            field: 0,
                        };
                        state.active_modal = Some(ModalKind::ProviderConnect);
                        return vec![Effect::RefreshHubData];
                    }
                    state.open_modal(ModalKind::Providers)
                }
                "models" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Models)
                }
                "hub" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Hub(state.hub_tab))
                }
                "plugins" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Plugins;
                    state.open_modal(ModalKind::Hub(HubTab::Plugins))
                }
                "skills" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Skills;
                    state.open_modal(ModalKind::Hub(HubTab::Skills))
                }
                "memory" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Memory;
                    state.open_modal(ModalKind::Hub(HubTab::Memory))
                }
                "mcp" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Mcp;
                    state.open_modal(ModalKind::Hub(HubTab::Mcp))
                }
                "schedule" | "cron" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Cron;
                    state.open_modal(ModalKind::Hub(HubTab::Cron))
                }
                "files" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Files)
                }
                "export" => {
                    state.clear_composer();
                    vec![Effect::ExportTranscript]
                }
                "compact" => {
                    state.clear_composer();
                    vec![Effect::CompactSession]
                }
                "copy" => {
                    state.clear_composer();
                    vec![Effect::CopyLastReply]
                }
                "diff" => {
                    state.clear_composer();
                    let mut eff = state.open_modal(ModalKind::Files);
                    eff.push(Effect::LoadGitDiff);
                    eff
                }
                "agents" | "subagents" => {
                    state.clear_composer();
                    if let Some(id) = arg
                        .strip_prefix("stop ")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return vec![Effect::StopSubagent(id.to_owned())];
                    }
                    vec![Effect::RefreshSubagents]
                }
                "theme" => {
                    state.clear_composer();
                    if !arg.is_empty() {
                        state.theme_slug = arg.to_owned();
                        return vec![Effect::SetTheme(arg.to_owned())];
                    }
                    state.open_modal(ModalKind::Theme)
                }
                "sidebars" | "zen" => {
                    state.clear_composer();
                    state.show_sidebars = !state.show_sidebars;
                    Vec::new()
                }
                "fork" => match state.active_session {
                    Some(id) => {
                        state.clear_composer();
                        vec![Effect::ForkSession(id)]
                    }
                    None => {
                        state.clear_composer();
                        state.lines.push(TranscriptLine::System(
                            "no active session to fork yet — submit a prompt first".to_owned(),
                        ));
                        Vec::new()
                    }
                },
                "delete" => match state.active_session {
                    Some(id) => {
                        state.clear_composer();
                        state.pending_delete = Some(id);
                        state.lines.push(TranscriptLine::System(
                            "press y to delete this session, any other key cancels".to_owned(),
                        ));
                        Vec::new()
                    }
                    None => {
                        state.clear_composer();
                        state.lines.push(TranscriptLine::System(
                            "no active session to delete".to_owned(),
                        ));
                        Vec::new()
                    }
                },
                "undo" => state.slash_undo(),
                "redo" => {
                    state.clear_composer();
                    if state.pending_undo.take().is_some() {
                        state
                            .lines
                            .push(TranscriptLine::System("staged undo cancelled".to_owned()));
                    } else if state.undo_applied {
                        state
                            .lines
                            .push(TranscriptLine::System("undo already applied".to_owned()));
                    } else {
                        state
                            .lines
                            .push(TranscriptLine::System("nothing to redo".to_owned()));
                    }
                    Vec::new()
                }
                "model" => state.slash_model(arg),
                "reasoning" => state.slash_reasoning(arg),
                "personality" => state.slash_personality(arg),
                "tools" => {
                    state.clear_composer();
                    state.lines.push(TranscriptLine::System(format!(
                        "tools ({}): {}",
                        state.tool_names.len(),
                        state.tool_names.join(", ")
                    )));
                    Vec::new()
                }
                "permissions" => {
                    state.clear_composer();
                    if state.permission_lines.is_empty() {
                        state.lines.push(TranscriptLine::System(
                            "no permission rules loaded (read-only)".to_owned(),
                        ));
                    } else {
                        for line in state.permission_lines.clone() {
                            state.lines.push(TranscriptLine::System(line));
                        }
                    }
                    Vec::new()
                }
                "clear" => {
                    state.clear_composer();
                    state.lines.clear();
                    state.scroll = 0;
                    Vec::new()
                }
                "quit" | "exit" => {
                    state.clear_composer();
                    state.quit = true;
                    vec![Effect::Quit]
                }
                _ => {
                    // Built-ins matched first (above); user templates
                    // are the fallback. Refresh so templates added
                    // since startup are picked up, then expand.
                    state.refresh_user_commands();
                    match state
                        .user_commands
                        .iter()
                        .find(|tmpl| tmpl.name == command)
                        .cloned()
                    {
                        Some(tmpl) => {
                            let expansion = crate::tui::commands::expand_template(&tmpl.body, arg);
                            state.clear_composer();
                            if expansion.is_empty() {
                                state.lines.push(TranscriptLine::System(format!(
                                    "/{command} expanded to an empty prompt"
                                )));
                                Vec::new()
                            } else {
                                state.history.push(expansion.clone());
                                state.history_index = None;
                                state.history_draft.clear();
                                state.running = true;
                                state.scroll = 0;
                                state.lines.push(TranscriptLine::User(expansion.clone()));
                                state.lines.push(TranscriptLine::Assistant(String::new()));
                                vec![Effect::SubmitTurn(expansion)]
                            }
                        }
                        None => {
                            state.clear_composer();
                            state.lines.push(TranscriptLine::System(format!(
                                "unknown command /{command} — try /help"
                            )));
                            Vec::new()
                        }
                    }
                }
            }
        };
        // Any slash command other than /redo abandons a staged undo
        // (confirming/cancelling happens on the next keypress, but a
        // typed command is a deliberate move away from the stage).
        if command != "redo" {
            self.pending_undo = None;
        }
        if self.running {
            self.clear_composer();
            self.lines.push(TranscriptLine::System(
                "commands unavailable while a turn is running (Enter/Esc cancel)".to_owned(),
            ));
            return Some(Vec::new());
        }
        Some(run_command(self))
    }
}
