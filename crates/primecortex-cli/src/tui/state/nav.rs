//! Session-list/transcript navigation keys and scrolling.

use super::*;

impl TuiState {
    pub(super) fn apply_key_session_list(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Up | Key::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                Vec::new()
            }
            Key::Down | Key::Char('j') => {
                if !self.sessions.is_empty() && self.selected + 1 < self.sessions.len() {
                    self.selected += 1;
                }
                Vec::new()
            }
            Key::Enter => {
                self.focus = Focus::Composer;
                match self.selected_session() {
                    Some(session) if Some(session.id) != self.active_session => {
                        vec![Effect::LoadSession(session.id)]
                    }
                    _ => Vec::new(),
                }
            }
            Key::Char('n') => {
                self.start_new_session();
                vec![Effect::NewSession]
            }
            Key::Char('d') | Key::Delete => {
                if let Some(session) = self.selected_session() {
                    self.pending_delete = Some(session.id);
                }
                Vec::new()
            }
            Key::Char('q') => {
                self.quit = true;
                vec![Effect::Quit]
            }
            Key::Tab | Key::BackTab | Key::Esc => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            Key::F5 => vec![Effect::RefreshSessions],
            _ => Vec::new(),
        }
    }

    pub(super) fn apply_key_transcript(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Up | Key::Char('k') => {
                self.scroll_up_n(2);
                Vec::new()
            }
            Key::Down | Key::Char('j') => {
                self.scroll_down_n(2);
                Vec::new()
            }
            Key::PageUp => {
                self.scroll_up_n(10);
                Vec::new()
            }
            Key::PageDown => {
                self.scroll_down_n(10);
                Vec::new()
            }
            Key::End | Key::Char('G') => {
                self.scroll = 0;
                Vec::new()
            }
            Key::Tab | Key::Esc => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            Key::BackTab => {
                self.focus = Focus::SessionList;
                Vec::new()
            }
            Key::Char('q') => {
                self.quit = true;
                vec![Effect::Quit]
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn scroll_up(&mut self, key: Key) {
        let step = if matches!(key, Key::PageUp) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_add(step);
    }

    pub(super) fn scroll_down(&mut self, key: Key) {
        let step = if matches!(key, Key::PageDown) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_sub(step);
    }

    pub(super) fn scroll_up_n(&mut self, step: usize) {
        self.scroll = self.scroll.saturating_add(step);
    }

    pub(super) fn scroll_down_n(&mut self, step: usize) {
        self.scroll = self.scroll.saturating_sub(step);
    }
}
