//! Session lifecycle and modal open/close.

use super::*;

impl TuiState {
    pub fn set_sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions;
        if self.selected >= self.sessions.len() {
            self.selected = self.sessions.len().saturating_sub(1);
        }
    }

    /// Reload user slash-command templates from `<data-dir>/commands`
    /// (always) and `<cwd>/.primecortex/commands` (trusted
    /// workspaces only); see [`crate::tui::commands`].
    pub fn refresh_user_commands(&mut self) {
        let data_dir = if self.data_dir.is_empty() {
            None
        } else {
            Some(std::path::Path::new(&self.data_dir))
        };
        let cwd = if self.cwd.is_empty() {
            None
        } else {
            Some(std::path::Path::new(&self.cwd))
        };
        self.user_commands = crate::tui::commands::load_user_commands(data_dir, cwd);
    }

    #[must_use]
    pub fn selected_session(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    pub fn load_transcript(&mut self, session_id: SessionId, lines: Vec<TranscriptLine>) {
        self.active_session = Some(session_id);
        self.lines = lines;
        self.scroll = 0;
        self.composer.clear();
        self.cursor = 0;
        self.focus = Focus::Composer;
        self.history_index = None;
        self.history_draft.clear();
        self.pending_delete = None;
        self.pending_undo = None;
        self.undo_applied = false;
        self.cancelling = false;
    }

    pub fn start_new_session(&mut self) {
        self.active_session = None;
        self.lines.clear();
        self.composer.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.focus = Focus::Composer;
        self.selected = 0;
        self.history_index = None;
        self.history_draft.clear();
        self.pending_delete = None;
        self.pending_undo = None;
        self.undo_applied = false;
        self.cancelling = false;
    }

    pub fn open_modal(&mut self, kind: ModalKind) -> Vec<Effect> {
        self.active_modal = Some(kind);
        self.palette_open = matches!(kind, ModalKind::Palette);
        self.modal_selected = 0;
        self.modal_scroll = 0;
        self.modal_query.clear();
        self.modal_status.clear();
        self.memory_draft_mode = false;
        self.memory_draft_text.clear();
        self.hub_draft_kind = HubDraftKind::None;
        self.hub_draft_input.clear();
        if matches!(kind, ModalKind::Palette) {
            self.palette_selected = 0;
        }
        if matches!(kind, ModalKind::Theme)
            && let Some(pos) = THEME_ITEMS.iter().position(|(s, _)| *s == self.theme_slug)
        {
            self.modal_selected = pos;
        }
        match kind {
            ModalKind::Providers | ModalKind::Models | ModalKind::Hub(_) | ModalKind::Files => {
                vec![Effect::RefreshHubData]
            }
            _ => Vec::new(),
        }
    }

    pub fn close_modal(&mut self) {
        self.active_modal = None;
        self.palette_open = false;
        self.modal_query.clear();
        self.modal_status.clear();
        self.memory_draft_mode = false;
        self.memory_draft_text.clear();
        self.hub_draft_kind = HubDraftKind::None;
        self.hub_draft_input.clear();
    }
}
