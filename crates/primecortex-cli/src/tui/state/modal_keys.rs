//! Key handling while a modal is open.

use super::*;

impl TuiState {
    pub(super) fn apply_key_modal(&mut self, modal: ModalKind, key: Key) -> Vec<Effect> {
        if modal == ModalKind::ProviderConnect {
            return self.apply_key_provider_connect(key);
        }
        if modal == ModalKind::CustomProvider {
            return self.apply_key_custom_provider(key);
        }
        if matches!(modal, ModalKind::Hub(_)) && self.hub_draft_kind != HubDraftKind::None {
            return self.apply_key_hub_draft(key);
        }
        if modal == ModalKind::Hub(HubTab::Memory) && self.memory_draft_mode {
            return match key {
                Key::Esc => {
                    self.memory_draft_mode = false;
                    self.memory_draft_text.clear();
                    Vec::new()
                }
                Key::Backspace => {
                    self.memory_draft_text.pop();
                    Vec::new()
                }
                Key::Enter => {
                    let text = self.memory_draft_text.trim().to_owned();
                    self.memory_draft_mode = false;
                    self.memory_draft_text.clear();
                    if text.is_empty() {
                        Vec::new()
                    } else {
                        self.modal_status = "saving memory...".to_owned();
                        vec![Effect::MemoryAdd {
                            kind: "fact".to_owned(),
                            text,
                        }]
                    }
                }
                Key::Char(c) => {
                    self.memory_draft_text.push(c);
                    Vec::new()
                }
                _ => Vec::new(),
            };
        }

        match key {
            Key::Esc => {
                self.close_modal();
                Vec::new()
            }
            Key::Up => {
                let count = self.modal_item_count();
                if count > 0 {
                    self.modal_selected = self.modal_selected.saturating_sub(1);
                    if modal == ModalKind::Palette {
                        self.palette_selected = self.modal_selected;
                    }
                    if modal == ModalKind::Theme {
                        return self.preview_selected_theme();
                    }
                }
                Vec::new()
            }
            Key::Down => {
                let count = self.modal_item_count();
                if self.modal_selected + 1 < count {
                    self.modal_selected += 1;
                    if modal == ModalKind::Palette {
                        self.palette_selected = self.modal_selected;
                    }
                    if modal == ModalKind::Theme {
                        return self.preview_selected_theme();
                    }
                }
                Vec::new()
            }
            Key::PageUp => {
                self.modal_selected = self.modal_selected.saturating_sub(8);
                Vec::new()
            }
            Key::PageDown => {
                let count = self.modal_item_count();
                if count > 0 {
                    self.modal_selected = (self.modal_selected + 8).min(count - 1);
                }
                Vec::new()
            }
            Key::Tab if matches!(modal, ModalKind::Hub(_)) => {
                let next = match self.hub_tab {
                    HubTab::Plugins => HubTab::Skills,
                    HubTab::Skills => HubTab::Memory,
                    HubTab::Memory => HubTab::Mcp,
                    HubTab::Mcp => HubTab::Cron,
                    HubTab::Cron => HubTab::Plugins,
                };
                self.switch_hub_tab(next);
                Vec::new()
            }
            Key::BackTab if matches!(modal, ModalKind::Hub(_)) => {
                let prev = match self.hub_tab {
                    HubTab::Plugins => HubTab::Cron,
                    HubTab::Skills => HubTab::Plugins,
                    HubTab::Memory => HubTab::Skills,
                    HubTab::Mcp => HubTab::Memory,
                    HubTab::Cron => HubTab::Mcp,
                };
                self.switch_hub_tab(prev);
                Vec::new()
            }
            Key::Char(c)
                if matches!(modal, ModalKind::Hub(_))
                    && self.modal_query.is_empty()
                    && matches!(c, '1' | '2' | '3' | '4' | '5') =>
            {
                let tab = match c {
                    '1' => HubTab::Plugins,
                    '2' => HubTab::Skills,
                    '3' => HubTab::Memory,
                    '4' => HubTab::Mcp,
                    _ => HubTab::Cron,
                };
                self.switch_hub_tab(tab);
                Vec::new()
            }
            Key::Char('c') if modal == ModalKind::Providers && self.modal_query.is_empty() => {
                self.active_modal = Some(ModalKind::CustomProvider);
                self.modal_status.clear();
                Vec::new()
            }
            Key::Char('a') if matches!(modal, ModalKind::Hub(_)) && self.modal_query.is_empty() => {
                self.start_hub_draft();
                Vec::new()
            }
            Key::Char('x') if modal == ModalKind::Providers && self.modal_query.is_empty() => {
                let filtered = self.filtered_provider_indices();
                if let Some(&idx) = filtered.get(self.modal_selected)
                    && let Some(p) = self.providers.get(idx)
                {
                    let id = p.id.clone();
                    self.modal_status = format!("removed `{id}`");
                    return vec![Effect::RemoveProvider(id)];
                }
                Vec::new()
            }
            Key::Char('x')
                if matches!(modal, ModalKind::Hub(HubTab::Plugins | HubTab::Skills))
                    && self.modal_query.is_empty() =>
            {
                self.remove_selected_hub_item()
            }
            Key::Char('r')
                if matches!(modal, ModalKind::Models | ModalKind::Providers)
                    && self.modal_query.is_empty() =>
            {
                self.modal_status = "fetching live models...".to_owned();
                vec![Effect::FetchProviderModels(self.provider_slug.clone())]
            }
            Key::F5 => vec![Effect::RefreshHubData],
            Key::Backspace => {
                self.modal_query.pop();
                self.modal_selected = 0;
                Vec::new()
            }
            Key::CtrlU => {
                self.modal_query.clear();
                self.modal_selected = 0;
                Vec::new()
            }
            Key::Char(c) if modal != ModalKind::Help => {
                self.modal_query.push(c);
                self.modal_selected = 0;
                Vec::new()
            }
            Key::Enter => self.activate_modal_selection(modal),
            _ => Vec::new(),
        }
    }
}
