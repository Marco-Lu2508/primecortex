//! Modal/hub selection activation and removal.

use super::*;

impl TuiState {
    pub(super) fn activate_modal_selection(&mut self, modal: ModalKind) -> Vec<Effect> {
        match modal {
            ModalKind::Palette => {
                let filtered = self.filtered_palette_indices();
                let idx = filtered
                    .get(self.modal_selected)
                    .copied()
                    .unwrap_or(self.palette_selected);
                self.close_modal();
                match idx {
                    0 => {
                        self.start_new_session();
                        vec![Effect::NewSession]
                    }
                    1 => self.open_modal(ModalKind::Providers),
                    2 => self.open_modal(ModalKind::Models),
                    3 => self.open_modal(ModalKind::Hub(self.hub_tab)),
                    4 => self.open_modal(ModalKind::Files),
                    5 => self.open_modal(ModalKind::Theme),
                    6 => {
                        self.show_thinking = !self.show_thinking;
                        Vec::new()
                    }
                    7 => {
                        self.show_tool_outputs = !self.show_tool_outputs;
                        let exp = self.show_tool_outputs;
                        for (_, e) in self.tool_outputs.values_mut() {
                            *e = exp;
                        }
                        Vec::new()
                    }
                    8 => {
                        self.show_sidebars = !self.show_sidebars;
                        Vec::new()
                    }
                    9 => {
                        self.focus = Focus::SessionList;
                        vec![Effect::ShowSessions]
                    }
                    10 => vec![Effect::RefreshSessions, Effect::RefreshHubData],
                    11 => self.open_modal(ModalKind::Tools),
                    12 => {
                        self.lines.clear();
                        self.tool_outputs.clear();
                        self.scroll = 0;
                        Vec::new()
                    }
                    13 => self.open_modal(ModalKind::Help),
                    14 => {
                        self.quit = true;
                        vec![Effect::Quit]
                    }
                    _ => Vec::new(),
                }
            }
            ModalKind::Providers => {
                let filtered = self.filtered_provider_indices();
                let Some(&idx) = filtered.get(self.modal_selected) else {
                    return Vec::new();
                };
                let Some(item) = self.providers.get(idx).cloned() else {
                    return Vec::new();
                };
                self.connect_form = ConnectForm {
                    provider_id: item.id,
                    provider_name: item.name,
                    note: item.note,
                    key_optional: item.key_optional,
                    api_key: String::new(),
                    base_url: item.base_url,
                    default_model: item.default_model,
                    field: 0,
                };
                self.active_modal = Some(ModalKind::ProviderConnect);
                self.modal_status.clear();
                Vec::new()
            }
            ModalKind::Models => {
                let filtered = self.filtered_models();
                if let Some((model_id, prov_id)) = filtered.get(self.modal_selected).cloned() {
                    self.model = model_id.clone();
                    self.provider_slug = prov_id.clone();
                    self.close_modal();
                    self.lines.push(TranscriptLine::System(format!(
                        "active model switched to {model_id} ({prov_id})"
                    )));
                    return vec![Effect::ActivateProviderModel {
                        provider_id: prov_id,
                        model: model_id,
                    }];
                }
                let custom = self.modal_query.trim().to_owned();
                if !custom.is_empty() {
                    self.model = custom.clone();
                    self.close_modal();
                    self.lines.push(TranscriptLine::System(format!(
                        "model set to {custom} for subsequent turns"
                    )));
                    return vec![Effect::SetModel(custom)];
                }
                Vec::new()
            }
            ModalKind::Hub(tab) => self.activate_hub_item(tab),
            ModalKind::Files => {
                let files = self.filtered_files();
                if let Some(path) = files.get(self.modal_selected).cloned() {
                    if self.file_preview_path == path {
                        self.insert_str_at_cursor(&format!("@file:{path} "));
                        self.close_modal();
                        return Vec::new();
                    }
                    return vec![Effect::LoadFilePreview(path)];
                }
                Vec::new()
            }
            ModalKind::Theme => {
                let effects = self.preview_selected_theme();
                self.close_modal();
                effects
            }
            ModalKind::Tools | ModalKind::Help => {
                self.close_modal();
                Vec::new()
            }
            ModalKind::ProviderConnect | ModalKind::CustomProvider => Vec::new(),
        }
    }

    pub(super) fn activate_hub_item(&mut self, tab: HubTab) -> Vec<Effect> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        match tab {
            HubTab::Plugins => {
                let items: Vec<TuiPluginItem> = self
                    .plugins
                    .iter()
                    .filter(|p| {
                        q.is_empty()
                            || p.name.to_ascii_lowercase().contains(&q)
                            || p.description.to_ascii_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();
                let Some(item) = items.get(self.modal_selected) else {
                    return Vec::new();
                };
                if !item.installed && !item.bundled {
                    self.modal_status = format!("installing plugin {}...", item.name);
                    vec![Effect::PluginInstallCatalog(item.name.clone())]
                } else {
                    let next = !item.enabled;
                    self.modal_status = format!(
                        "{} plugin {}...",
                        if next { "enabling" } else { "disabling" },
                        item.name
                    );
                    vec![Effect::PluginToggle {
                        name: item.name.clone(),
                        enabled: next,
                    }]
                }
            }
            HubTab::Skills => {
                let items: Vec<TuiSkillItem> = self
                    .skills
                    .iter()
                    .filter(|s| {
                        q.is_empty()
                            || s.name.to_ascii_lowercase().contains(&q)
                            || s.description.to_ascii_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();
                let Some(item) = items.get(self.modal_selected) else {
                    return Vec::new();
                };
                if !item.installed {
                    self.modal_status = format!("installing skill template {}...", item.name);
                    vec![Effect::SkillInstallTemplate(item.name.clone())]
                } else {
                    self.modal_status =
                        format!("skill `{}` is installed ({})", item.name, item.status);
                    Vec::new()
                }
            }
            HubTab::Memory => {
                let items: Vec<TuiMemoryItem> = self
                    .memories
                    .iter()
                    .filter(|m| {
                        q.is_empty()
                            || m.content.to_ascii_lowercase().contains(&q)
                            || m.kind.to_ascii_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();
                if let Some(item) = items.get(self.modal_selected) {
                    self.insert_str_at_cursor(&item.content);
                    self.close_modal();
                }
                Vec::new()
            }
            HubTab::Mcp | HubTab::Cron => {
                self.close_modal();
                Vec::new()
            }
        }
    }

    pub(super) fn remove_selected_hub_item(&mut self) -> Vec<Effect> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        match self.hub_tab {
            HubTab::Plugins => {
                let items: Vec<&TuiPluginItem> = self
                    .plugins
                    .iter()
                    .filter(|p| {
                        q.is_empty()
                            || p.name.to_ascii_lowercase().contains(&q)
                            || p.description.to_ascii_lowercase().contains(&q)
                    })
                    .collect();
                if let Some(item) = items.get(self.modal_selected)
                    && item.installed
                {
                    return vec![Effect::PluginRemove(item.name.clone())];
                }
            }
            HubTab::Skills => {
                let items: Vec<&TuiSkillItem> = self
                    .skills
                    .iter()
                    .filter(|s| {
                        q.is_empty()
                            || s.name.to_ascii_lowercase().contains(&q)
                            || s.description.to_ascii_lowercase().contains(&q)
                    })
                    .collect();
                if let Some(item) = items.get(self.modal_selected)
                    && item.installed
                {
                    return vec![Effect::SkillRemove(item.name.clone())];
                }
            }
            _ => {}
        }
        Vec::new()
    }
}
