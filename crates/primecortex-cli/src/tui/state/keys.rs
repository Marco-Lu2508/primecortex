//! Top-level key dispatch and paste handling.

use super::*;

impl TuiState {
    pub fn apply_key(&mut self, key: Key) -> Vec<Effect> {
        if self.quit {
            return Vec::new();
        }
        if matches!(key, Key::CtrlC) {
            self.quit = true;
            if self.pending_approval.take().is_some() {
                return vec![Effect::AnswerApproval(false), Effect::Quit];
            }
            if self.running {
                // CLI-6: stay `running` (now `cancelling`) until the
                // cancelled turn's TurnDone lands — submit stays blocked.
                self.cancelling = true;
                return vec![Effect::CancelTurn, Effect::Quit];
            }
            return vec![Effect::Quit];
        }
        if let Some(id) = self.pending_delete {
            self.pending_delete = None;
            return if matches!(key, Key::Char('y' | 'Y')) {
                vec![Effect::DeleteSession(id)]
            } else {
                self.lines
                    .push(TranscriptLine::System("delete cancelled".to_owned()));
                Vec::new()
            };
        }
        // Staged `/undo`: `y` confirms, any other key cancels —
        // except while typing a slash command (composer starts with
        // `/`), so `/redo` reaches the normal command path and
        // cancels the stage there.
        let typing_slash = self.composer.starts_with('/');
        if self.pending_undo.is_some() && !typing_slash && !matches!(key, Key::Char('/')) {
            let staged = self.pending_undo.take();
            return match (staged, key) {
                (Some(staged), Key::Char('y' | 'Y')) => {
                    self.undo_applied = true;
                    vec![Effect::RestoreCheckpoint {
                        session_id: staged.session_id,
                        checkpoint_id: staged.checkpoint_id,
                    }]
                }
                _ => {
                    self.lines
                        .push(TranscriptLine::System("undo cancelled".to_owned()));
                    Vec::new()
                }
            };
        }
        if self.pending_approval.is_some() {
            return match key {
                Key::Char('y' | 'Y') => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(true)]
                }
                Key::Char('n' | 'N') | Key::Esc => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(false)]
                }
                _ => Vec::new(),
            };
        }
        if let Key::Paste(text) = key {
            return self.apply_paste(&text);
        }

        // Global modal shortcuts
        match key {
            Key::CtrlK => {
                if self.active_modal == Some(ModalKind::Palette) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Palette);
            }
            Key::CtrlP => {
                if self.active_modal == Some(ModalKind::Providers) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Providers);
            }
            Key::CtrlM => {
                if self.active_modal == Some(ModalKind::Models) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Models);
            }
            Key::CtrlG => {
                if matches!(self.active_modal, Some(ModalKind::Hub(_))) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Hub(self.hub_tab));
            }
            Key::CtrlB => {
                self.show_sidebars = !self.show_sidebars;
                return Vec::new();
            }
            Key::CtrlN => {
                self.close_modal();
                self.start_new_session();
                return vec![Effect::NewSession];
            }
            Key::CtrlE => {
                if self.active_modal == Some(ModalKind::Files) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Files);
            }
            Key::CtrlO => {
                self.show_tool_outputs = !self.show_tool_outputs;
                let expanded = self.show_tool_outputs;
                for (_, exp) in self.tool_outputs.values_mut() {
                    *exp = expanded;
                }
                return Vec::new();
            }
            Key::F1 => {
                if self.active_modal == Some(ModalKind::Help) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Help);
            }
            _ => {}
        }

        // Sync legacy `palette_open` flag if caller toggled it directly in tests.
        if self.palette_open && self.active_modal.is_none() {
            self.active_modal = Some(ModalKind::Palette);
        }

        if let Some(modal) = self.active_modal {
            return self.apply_key_modal(modal, key);
        }

        match self.focus {
            Focus::SessionList => self.apply_key_session_list(key),
            Focus::Transcript => self.apply_key_transcript(key),
            Focus::Composer => self.apply_key_composer(key),
        }
    }

    pub(super) fn apply_paste(&mut self, raw: &str) -> Vec<Effect> {
        let clean: String = raw
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        let single_line: String = clean
            .chars()
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect();
        match self.active_modal {
            Some(ModalKind::ProviderConnect) => {
                match self.connect_form.field {
                    0 => self.connect_form.api_key.push_str(single_line.trim()),
                    1 => self.connect_form.base_url.push_str(single_line.trim()),
                    _ => self.connect_form.default_model.push_str(single_line.trim()),
                }
                Vec::new()
            }
            Some(ModalKind::CustomProvider) => {
                match self.custom_form.field {
                    0 => self.custom_form.id.push_str(single_line.trim()),
                    2 => self.custom_form.base_url.push_str(single_line.trim()),
                    3 => self.custom_form.api_key.push_str(single_line.trim()),
                    4 => self.custom_form.default_model.push_str(single_line.trim()),
                    _ => {}
                }
                Vec::new()
            }
            Some(ModalKind::Hub(_)) if self.hub_draft_kind != HubDraftKind::None => {
                self.hub_draft_input.push_str(&single_line);
                Vec::new()
            }
            Some(ModalKind::Hub(HubTab::Memory)) if self.memory_draft_mode => {
                self.memory_draft_text.push_str(&single_line);
                Vec::new()
            }
            Some(_) => {
                self.modal_query.push_str(&single_line);
                self.modal_selected = 0;
                Vec::new()
            }
            None => {
                self.focus = Focus::Composer;
                self.insert_str_at_cursor(&clean);
                self.autocomplete_selected = 0;
                Vec::new()
            }
        }
    }

    pub(super) fn preview_selected_theme(&mut self) -> Vec<Effect> {
        if let Some((slug, _)) = THEME_ITEMS.get(self.modal_selected) {
            self.theme_slug = (*slug).to_owned();
            return vec![Effect::SetTheme(self.theme_slug.clone())];
        }
        Vec::new()
    }

    pub fn switch_hub_tab(&mut self, tab: HubTab) {
        self.hub_tab = tab;
        self.active_modal = Some(ModalKind::Hub(tab));
        self.modal_selected = 0;
        self.modal_scroll = 0;
        self.modal_status.clear();
    }
}
