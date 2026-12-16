//! Hub drafts and the custom-provider form.

use super::*;

impl TuiState {
    pub(super) fn start_hub_draft(&mut self) {
        self.hub_draft_input.clear();
        self.hub_draft_kind = match self.hub_tab {
            HubTab::Plugins => HubDraftKind::Plugin,
            HubTab::Skills => HubDraftKind::Skill,
            HubTab::Memory => {
                self.memory_draft_mode = true;
                self.memory_draft_text.clear();
                HubDraftKind::None
            }
            HubTab::Mcp => HubDraftKind::Mcp,
            HubTab::Cron => HubDraftKind::Cron,
        };
    }

    pub(super) fn apply_key_hub_draft(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Esc => {
                self.hub_draft_kind = HubDraftKind::None;
                self.hub_draft_input.clear();
                Vec::new()
            }
            Key::Backspace => {
                self.hub_draft_input.pop();
                Vec::new()
            }
            Key::Char(c) => {
                self.hub_draft_input.push(c);
                Vec::new()
            }
            Key::Enter => {
                let raw = self.hub_draft_input.trim().to_owned();
                let kind = self.hub_draft_kind;
                self.hub_draft_kind = HubDraftKind::None;
                self.hub_draft_input.clear();
                if raw.is_empty() {
                    return Vec::new();
                }
                match kind {
                    HubDraftKind::Plugin => {
                        let (name, desc) = raw
                            .split_once('|')
                            .or_else(|| raw.split_once(' '))
                            .map_or((raw.as_str(), "Custom plugin"), |(a, b)| {
                                (a.trim(), b.trim())
                            });
                        vec![Effect::PluginCreate {
                            name: name.to_owned(),
                            description: desc.to_owned(),
                        }]
                    }
                    HubDraftKind::Skill => {
                        let (name, desc) = raw
                            .split_once('|')
                            .or_else(|| raw.split_once(' '))
                            .map_or((raw.as_str(), "Custom skill"), |(a, b)| {
                                (a.trim(), b.trim())
                            });
                        vec![Effect::SkillCreate {
                            name: name.to_owned(),
                            description: desc.to_owned(),
                        }]
                    }
                    HubDraftKind::Mcp => {
                        let (name, cmd) = raw
                            .split_once('|')
                            .or_else(|| raw.split_once('='))
                            .map_or((raw.as_str(), ""), |(a, b)| (a.trim(), b.trim()));
                        if cmd.is_empty() {
                            self.modal_status = "format: name|command_or_url".to_owned();
                            Vec::new()
                        } else {
                            vec![Effect::McpAddServer {
                                name: name.to_owned(),
                                command_or_url: cmd.to_owned(),
                            }]
                        }
                    }
                    HubDraftKind::Cron => {
                        let parts: Vec<&str> = raw.splitn(3, '|').map(str::trim).collect();
                        if parts.len() < 3 {
                            self.modal_status = "format: label|0 * * * *|prompt".to_owned();
                            Vec::new()
                        } else {
                            vec![Effect::ScheduleAddJob {
                                label: parts[0].to_owned(),
                                cron: parts[1].to_owned(),
                                prompt: parts[2].to_owned(),
                            }]
                        }
                    }
                    HubDraftKind::Memory | HubDraftKind::None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn apply_key_custom_provider(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Esc => {
                self.active_modal = Some(ModalKind::Providers);
                self.modal_status.clear();
                Vec::new()
            }
            Key::Tab | Key::Down => {
                self.custom_form.field = (self.custom_form.field + 1) % 5;
                Vec::new()
            }
            Key::BackTab | Key::Up => {
                self.custom_form.field = if self.custom_form.field == 0 {
                    4
                } else {
                    self.custom_form.field - 1
                };
                Vec::new()
            }
            Key::Left | Key::Right | Key::Char(' ') if self.custom_form.field == 1 => {
                self.custom_form.wire_idx =
                    (self.custom_form.wire_idx + 1) % CustomProviderForm::WIRES.len();
                Vec::new()
            }
            Key::CtrlU => {
                match self.custom_form.field {
                    0 => self.custom_form.id.clear(),
                    2 => self.custom_form.base_url.clear(),
                    3 => self.custom_form.api_key.clear(),
                    4 => self.custom_form.default_model.clear(),
                    _ => {}
                }
                Vec::new()
            }
            Key::Backspace => {
                match self.custom_form.field {
                    0 => {
                        self.custom_form.id.pop();
                    }
                    2 => {
                        self.custom_form.base_url.pop();
                    }
                    3 => {
                        self.custom_form.api_key.pop();
                    }
                    4 => {
                        self.custom_form.default_model.pop();
                    }
                    _ => {}
                }
                Vec::new()
            }
            Key::Char(c) => {
                match self.custom_form.field {
                    0 => self.custom_form.id.push(c),
                    2 => self.custom_form.base_url.push(c),
                    3 => self.custom_form.api_key.push(c),
                    4 => self.custom_form.default_model.push(c),
                    _ => {}
                }
                Vec::new()
            }
            Key::Enter => self.submit_custom_provider(),
            _ => Vec::new(),
        }
    }

    pub(super) fn submit_custom_provider(&mut self) -> Vec<Effect> {
        let id = self.custom_form.id.trim().to_ascii_lowercase();
        let base_url = self.custom_form.base_url.trim().to_owned();
        if id.is_empty() || base_url.is_empty() {
            self.modal_status = "slug and base URL are required".to_owned();
            return Vec::new();
        }
        let wire = self.custom_form.wire_str().to_owned();
        let api_key = self.custom_form.api_key.trim().to_owned();
        let default_model = if self.custom_form.default_model.trim().is_empty() {
            "default".to_owned()
        } else {
            self.custom_form.default_model.trim().to_owned()
        };
        let name = id.clone();
        self.close_modal();
        self.lines.push(TranscriptLine::System(format!(
            "connected custom provider `{id}` ({wire} @ {base_url}, model={default_model})"
        )));
        vec![Effect::SaveCustomProvider {
            id,
            name,
            wire,
            base_url,
            api_key,
            default_model,
        }]
    }
}
