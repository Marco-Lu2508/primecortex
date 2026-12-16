//! Provider-connect form keys and submit.

use super::*;

impl TuiState {
    pub(super) fn apply_key_provider_connect(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Esc => {
                self.active_modal = Some(ModalKind::Providers);
                self.modal_status.clear();
                Vec::new()
            }
            Key::Tab | Key::Down => {
                self.connect_form.field = (self.connect_form.field + 1) % 3;
                Vec::new()
            }
            Key::BackTab | Key::Up => {
                self.connect_form.field = if self.connect_form.field == 0 {
                    2
                } else {
                    self.connect_form.field - 1
                };
                Vec::new()
            }
            Key::CtrlU => {
                match self.connect_form.field {
                    0 => self.connect_form.api_key.clear(),
                    1 => self.connect_form.base_url.clear(),
                    _ => self.connect_form.default_model.clear(),
                }
                Vec::new()
            }
            Key::Backspace => {
                match self.connect_form.field {
                    0 => {
                        self.connect_form.api_key.pop();
                    }
                    1 => {
                        self.connect_form.base_url.pop();
                    }
                    _ => {
                        self.connect_form.default_model.pop();
                    }
                }
                Vec::new()
            }
            Key::Char(c) => {
                match self.connect_form.field {
                    0 => self.connect_form.api_key.push(c),
                    1 => self.connect_form.base_url.push(c),
                    _ => self.connect_form.default_model.push(c),
                }
                Vec::new()
            }
            Key::Enter => self.submit_provider_connect(),
            _ => Vec::new(),
        }
    }

    pub(super) fn submit_provider_connect(&mut self) -> Vec<Effect> {
        let id = self.connect_form.provider_id.clone();
        if id.is_empty() {
            self.active_modal = Some(ModalKind::Providers);
            return Vec::new();
        }
        let api_key = self.connect_form.api_key.trim().to_owned();
        let base_url = self.connect_form.base_url.trim().to_owned();
        let default_model = self.connect_form.default_model.trim().to_owned();
        if !self.connect_form.key_optional && api_key.is_empty() {
            // If a key already exists (env or saved), allow activating with empty input.
            let already_ready = self
                .providers
                .iter()
                .find(|p| p.id == id)
                .is_some_and(|p| p.status == "saved" || p.status == "env");
            if !already_ready {
                self.modal_status = "enter an API key (or Esc to go back)".to_owned();
                return Vec::new();
            }
        }
        self.close_modal();
        self.lines.push(TranscriptLine::System(format!(
            "connected provider `{id}` (key: {})",
            if api_key.is_empty() {
                "existing/local".to_owned()
            } else {
                mask_key(&api_key)
            }
        )));
        vec![Effect::SaveProvider {
            id,
            api_key,
            base_url,
            default_model,
            activate: true,
        }]
    }

    pub(super) fn apply_autocomplete_item(&mut self, value: &str) {
        if value.starts_with('/') {
            self.composer = value.to_owned();
            self.cursor = self.composer.chars().count();
            self.autocomplete_selected = 0;
            return;
        }
        let before: String = self.composer.chars().take(self.cursor).collect();
        let after: String = self.composer.chars().skip(self.cursor).collect();
        if let Some(at_pos) = before.rfind('@') {
            // SAFETY-UTF8: `at_pos` is the byte index of `@` in `before`
            // per `rfind` on the same string.
            #[allow(clippy::string_slice)]
            let head = &before[..at_pos];
            self.composer = format!("{head}{value} {after}");
            self.cursor = format!("{head}{value} ").chars().count();
        }
        self.autocomplete_selected = 0;
    }
}
