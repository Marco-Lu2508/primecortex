//! Composer text-editing primitives (insert, delete, history).

use super::*;

impl TuiState {
    pub(super) fn insert_char(&mut self, c: char) {
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.insert(idx, c);
        self.cursor += 1;
    }

    pub(super) fn insert_str_at_cursor(&mut self, text: &str) {
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.insert_str(idx, text);
        self.cursor += text.chars().count();
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor - 1);
        self.composer.remove(idx);
        self.cursor -= 1;
    }

    pub(super) fn delete_word_backwards(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.composer.chars().collect();
        let mut new_cursor = self.cursor;
        while new_cursor > 0 && chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        while new_cursor > 0 && !chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        let start = byte_index_of_char(&self.composer, new_cursor);
        let end = byte_index_of_char(&self.composer, self.cursor);
        // SAFETY-UTF8: `start`/`end` come from `byte_index_of_char`
        // (char-count cursor mapped through `char_indices`).
        self.composer.replace_range(start..end, "");
        self.cursor = new_cursor;
    }

    pub(super) fn delete_at_cursor(&mut self) {
        if self.cursor >= self.composer.chars().count() {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.remove(idx);
    }

    pub(super) fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_draft = self.composer.clone();
                let idx = self.history.len() - 1;
                self.history_index = Some(idx);
                self.composer.clone_from(&self.history[idx]);
            }
            Some(0) => return,
            Some(idx) => {
                self.history_index = Some(idx - 1);
                self.composer.clone_from(&self.history[idx - 1]);
            }
        }
        self.cursor = self.composer.chars().count();
    }

    pub(super) fn history_next(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        if idx + 1 < self.history.len() {
            self.history_index = Some(idx + 1);
            self.composer.clone_from(&self.history[idx + 1]);
        } else {
            self.history_index = None;
            self.composer.clone_from(&self.history_draft);
            self.history_draft.clear();
        }
        self.cursor = self.composer.chars().count();
    }
}
