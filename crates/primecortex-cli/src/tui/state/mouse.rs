//! Mouse event handling.

use super::*;

impl TuiState {
    /// Handle one translated mouse event (wheel / clicks on menus, panes, modals, approvals).
    pub fn apply_mouse(&mut self, kind: MouseKind) -> Vec<Effect> {
        if self.quit {
            return Vec::new();
        }
        match kind {
            MouseKind::ScrollUp => {
                if self.active_modal.is_some() {
                    return self.apply_mouse(MouseKind::ModalScrollUp);
                }
                self.scroll_up_n(3);
                Vec::new()
            }
            MouseKind::ScrollDown => {
                if self.active_modal.is_some() {
                    return self.apply_mouse(MouseKind::ModalScrollDown);
                }
                self.scroll_down_n(3);
                Vec::new()
            }
            MouseKind::ScrollSessionsUp => {
                self.session_scroll = self.session_scroll.saturating_sub(2);
                Vec::new()
            }
            MouseKind::ScrollSessionsDown => {
                if self.session_scroll + 1 < self.sessions.len() {
                    self.session_scroll += 1;
                }
                Vec::new()
            }
            MouseKind::ModalScrollUp => {
                self.modal_selected = self.modal_selected.saturating_sub(1);
                if self.active_modal == Some(ModalKind::Palette) {
                    self.palette_selected = self.modal_selected;
                }
                Vec::new()
            }
            MouseKind::ModalScrollDown => {
                let count = self.modal_item_count();
                if self.modal_selected + 1 < count {
                    self.modal_selected += 1;
                    if self.active_modal == Some(ModalKind::Palette) {
                        self.palette_selected = self.modal_selected;
                    }
                }
                Vec::new()
            }
            MouseKind::ClickComposer => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            MouseKind::ClickTranscript => {
                self.focus = Focus::Transcript;
                Vec::new()
            }
            MouseKind::ClickSession(index) => {
                let Some(session) = self.sessions.get(index) else {
                    return Vec::new();
                };
                self.selected = index;
                self.focus = Focus::SessionList;
                if Some(session.id) != self.active_session {
                    vec![Effect::LoadSession(session.id)]
                } else {
                    Vec::new()
                }
            }
            MouseKind::ClickNewSessionBtn => {
                self.close_modal();
                self.start_new_session();
                vec![Effect::NewSession]
            }
            MouseKind::ClickDeleteSessionBtn => {
                if let Some(id) = self
                    .active_session
                    .or_else(|| self.selected_session().map(|s| s.id))
                {
                    self.pending_delete = Some(id);
                }
                Vec::new()
            }
            MouseKind::ClickApproval(allowed) => {
                if self.pending_approval.take().is_some() {
                    return vec![Effect::AnswerApproval(allowed)];
                }
                Vec::new()
            }
            MouseKind::ClickDeleteConfirm(yes) => {
                if let Some(id) = self.pending_delete.take()
                    && yes
                {
                    return vec![Effect::DeleteSession(id)];
                }
                Vec::new()
            }
            MouseKind::ClickTopMenu(action) => {
                if self.pending_approval.is_some() || self.pending_delete.is_some() {
                    return Vec::new();
                }
                match action {
                    TopMenuAction::NewSession => {
                        self.close_modal();
                        self.start_new_session();
                        vec![Effect::NewSession]
                    }
                    TopMenuAction::Providers => self.open_modal(ModalKind::Providers),
                    TopMenuAction::Models => self.open_modal(ModalKind::Models),
                    TopMenuAction::Hub => self.open_modal(ModalKind::Hub(self.hub_tab)),
                    TopMenuAction::Files => self.open_modal(ModalKind::Files),
                    TopMenuAction::Tools => self.open_modal(ModalKind::Tools),
                    TopMenuAction::Theme => self.open_modal(ModalKind::Theme),
                    TopMenuAction::Help => self.open_modal(ModalKind::Help),
                    TopMenuAction::Palette => self.open_modal(ModalKind::Palette),
                    TopMenuAction::ToggleSidebars => {
                        self.show_sidebars = !self.show_sidebars;
                        Vec::new()
                    }
                }
            }
            MouseKind::ClickHubTab(tab) => {
                self.switch_hub_tab(tab);
                Vec::new()
            }
            MouseKind::ClickModalField(field) => {
                if self.active_modal == Some(ModalKind::ProviderConnect) {
                    self.connect_form.field = field.min(2);
                } else if self.active_modal == Some(ModalKind::CustomProvider) {
                    if field == 1 && self.custom_form.field == 1 {
                        self.custom_form.wire_idx =
                            (self.custom_form.wire_idx + 1) % CustomProviderForm::WIRES.len();
                    }
                    self.custom_form.field = field.min(4);
                }
                Vec::new()
            }
            MouseKind::ClickToolRow(line_idx) => {
                self.focus = Focus::Transcript;
                if let Some((_, exp)) = self.tool_outputs.get_mut(&line_idx) {
                    *exp = !*exp;
                }
                Vec::new()
            }
            MouseKind::ClickAutocomplete(idx) => {
                let items = self.autocomplete_items();
                if let Some((val, _)) = items.get(idx) {
                    self.apply_autocomplete_item(val);
                    if val.starts_with('/')
                        && !val.ends_with(' ')
                        && let Some(effects) = self.try_slash_command()
                    {
                        return effects;
                    }
                }
                Vec::new()
            }
            MouseKind::ClickModalRow(row) => {
                let Some(modal) = self.active_modal else {
                    return Vec::new();
                };
                let count = self.modal_item_count();
                if row < count {
                    let same_row = self.modal_selected == row;
                    self.modal_selected = row;
                    if modal == ModalKind::Palette {
                        self.palette_selected = row;
                    }
                    if modal == ModalKind::Theme {
                        return self.preview_selected_theme();
                    }
                    if modal == ModalKind::Files {
                        return self.activate_modal_selection(ModalKind::Files);
                    }
                    // Single click in Palette / Models / Providers opens or executes immediately for snappy mouse UX.
                    if same_row
                        || matches!(
                            modal,
                            ModalKind::Palette | ModalKind::Providers | ModalKind::Models
                        )
                    {
                        return self.activate_modal_selection(modal);
                    }
                }
                Vec::new()
            }
            MouseKind::ClickModalButton(btn) => {
                let Some(modal) = self.active_modal else {
                    return Vec::new();
                };
                match btn {
                    ModalButton::Close => {
                        if matches!(
                            modal,
                            ModalKind::ProviderConnect | ModalKind::CustomProvider
                        ) {
                            self.active_modal = Some(ModalKind::Providers);
                            self.modal_status.clear();
                        } else {
                            self.close_modal();
                        }
                        Vec::new()
                    }
                    ModalButton::Primary => {
                        if modal == ModalKind::ProviderConnect {
                            self.submit_provider_connect()
                        } else if modal == ModalKind::CustomProvider {
                            self.submit_custom_provider()
                        } else {
                            self.activate_modal_selection(modal)
                        }
                    }
                    ModalButton::Secondary => {
                        if matches!(modal, ModalKind::Hub(_)) {
                            self.start_hub_draft();
                        } else if modal == ModalKind::Providers {
                            self.active_modal = Some(ModalKind::CustomProvider);
                            self.modal_status.clear();
                        } else if modal == ModalKind::Files {
                            let files = self.filtered_files();
                            if let Some(path) = files.get(self.modal_selected).cloned() {
                                self.insert_str_at_cursor(&format!("@file:{path} "));
                                self.close_modal();
                            }
                        }
                        Vec::new()
                    }
                    ModalButton::Danger => {
                        if modal == ModalKind::ProviderConnect {
                            let id = self.connect_form.provider_id.clone();
                            self.active_modal = Some(ModalKind::Providers);
                            return vec![Effect::RemoveProvider(id)];
                        }
                        if matches!(modal, ModalKind::Hub(HubTab::Plugins | HubTab::Skills)) {
                            return self.remove_selected_hub_item();
                        }
                        Vec::new()
                    }
                    ModalButton::Refresh => {
                        if matches!(modal, ModalKind::Models | ModalKind::Providers) {
                            self.modal_status = "fetching live models...".to_owned();
                            return vec![Effect::FetchProviderModels(self.provider_slug.clone())];
                        }
                        vec![Effect::RefreshHubData]
                    }
                }
            }
            MouseKind::ClickOutsideModal => {
                self.close_modal();
                Vec::new()
            }
        }
    }
}
