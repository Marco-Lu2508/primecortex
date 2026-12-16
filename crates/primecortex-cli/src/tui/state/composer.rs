//! Composer key handling (submit/clear; text-edit primitives live in `edit`).

use super::*;

impl TuiState {
    pub(super) fn apply_key_composer(&mut self, key: Key) -> Vec<Effect> {
        let ac = self.autocomplete_items();
        if !ac.is_empty() {
            match key {
                Key::Up => {
                    self.autocomplete_selected = self.autocomplete_selected.saturating_sub(1);
                    return Vec::new();
                }
                Key::Down => {
                    if self.autocomplete_selected + 1 < ac.len() {
                        self.autocomplete_selected += 1;
                    }
                    return Vec::new();
                }
                Key::Tab => {
                    let idx = self.autocomplete_selected.min(ac.len() - 1);
                    let val = ac[idx].0.clone();
                    self.apply_autocomplete_item(&val);
                    return Vec::new();
                }
                Key::Esc => {
                    self.composer.clear();
                    self.cursor = 0;
                    self.autocomplete_selected = 0;
                    return Vec::new();
                }
                _ => {}
            }
        }
        match key {
            Key::Char(c) => {
                if self.composer.is_empty() && !self.running {
                    match c {
                        'q' => {
                            self.quit = true;
                            return vec![Effect::Quit];
                        }
                        'n' => {
                            self.start_new_session();
                            return vec![Effect::NewSession];
                        }
                        _ => {}
                    }
                }
                if c == 'q' && self.composer.is_empty() && self.running {
                    self.cancelling = true;
                    self.quit = true;
                    return vec![Effect::CancelTurn, Effect::Quit];
                }
                self.insert_char(c);
                self.autocomplete_selected = 0;
                Vec::new()
            }
            Key::Backspace => {
                self.backspace();
                self.autocomplete_selected = 0;
                Vec::new()
            }
            Key::Delete => {
                self.delete_at_cursor();
                Vec::new()
            }
            Key::CtrlU => {
                self.composer.clear();
                self.cursor = 0;
                Vec::new()
            }
            Key::CtrlW => {
                self.delete_word_backwards();
                Vec::new()
            }
            Key::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Vec::new()
            }
            Key::Right => {
                let len = self.composer.chars().count();
                if self.cursor < len {
                    self.cursor += 1;
                }
                Vec::new()
            }
            Key::Home => {
                self.cursor = 0;
                Vec::new()
            }
            Key::End => {
                self.cursor = self.composer.chars().count();
                Vec::new()
            }
            Key::Enter => {
                if let Some(effects) = self.try_slash_command() {
                    return effects;
                }
                if self.running {
                    // CLI-6: while cancelling, Enter must not submit
                    // (or steer into) a still-stopping turn — the
                    // composer text is kept for after TurnDone.
                    if self.cancelling {
                        if !self.composer.trim().is_empty() {
                            self.lines.push(TranscriptLine::System(
                                "[turn still stopping — wait for it to finish before sending]"
                                    .to_owned(),
                            ));
                            self.scroll = 0;
                        }
                        return Vec::new();
                    }
                    let steer = self.composer.trim().to_owned();
                    if steer.is_empty() {
                        self.cancelling = true;
                        return vec![Effect::CancelTurn];
                    }
                    self.clear_composer();
                    self.lines
                        .push(TranscriptLine::System(format!("[steer queued] {steer}")));
                    self.scroll = 0;
                    return vec![Effect::SteerTurn(steer)];
                }
                let text = self.composer.trim().to_owned();
                if text.is_empty() {
                    self.focus = Focus::SessionList;
                    return Vec::new();
                }
                self.history.push(text.clone());
                self.history_index = None;
                self.history_draft.clear();
                self.composer.clear();
                self.cursor = 0;
                self.running = true;
                self.scroll = 0;
                self.lines.push(TranscriptLine::User(text.clone()));
                self.lines.push(TranscriptLine::Assistant(String::new()));
                vec![Effect::SubmitTurn(text)]
            }
            Key::ShiftEnter => {
                self.insert_char('\n');
                Vec::new()
            }
            Key::CtrlT => {
                self.show_thinking = !self.show_thinking;
                Vec::new()
            }
            Key::Up => {
                if self.history_index.is_some() || !self.composer.is_empty() {
                    self.history_prev();
                } else {
                    self.scroll_up(Key::Up);
                }
                Vec::new()
            }
            Key::Down => {
                if self.history_index.is_some() {
                    self.history_next();
                } else {
                    self.scroll_down(Key::Down);
                }
                Vec::new()
            }
            Key::PageUp => {
                self.scroll_up(key);
                Vec::new()
            }
            Key::PageDown => {
                self.scroll_down(key);
                Vec::new()
            }
            Key::Tab => {
                self.focus = if self.show_sidebars {
                    Focus::SessionList
                } else {
                    Focus::Transcript
                };
                Vec::new()
            }
            Key::BackTab => {
                self.focus = Focus::Transcript;
                Vec::new()
            }
            Key::F5 => vec![Effect::RefreshSessions, Effect::RefreshHubData],
            Key::Esc => {
                if self.running {
                    // CLI-6: cancelling, not stopped — TurnDone clears.
                    self.cancelling = true;
                    vec![Effect::CancelTurn]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn clear_composer(&mut self) {
        self.composer.clear();
        self.cursor = 0;
        self.history_index = None;
        self.history_draft.clear();
    }
}
