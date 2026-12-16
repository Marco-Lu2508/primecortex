//! Modal/hub filtering and selection counts.

use super::*;

impl TuiState {
    /// Filtered workspace file paths for `ModalKind::Files`.
    #[must_use]
    pub fn filtered_files(&self) -> Vec<String> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        self.workspace_files
            .iter()
            .filter(|f| q.is_empty() || f.to_ascii_lowercase().contains(&q))
            .cloned()
            .collect()
    }

    /// Live composer autocomplete items (`/` slash commands or `@` mentions).
    #[must_use]
    pub fn autocomplete_items(&self) -> Vec<(String, String)> {
        if self.active_modal.is_some()
            || self.focus != Focus::Composer
            || self.pending_approval.is_some()
            || self.pending_delete.is_some()
            || self.pending_undo.is_some()
            || self.running
        {
            return Vec::new();
        }
        if self.composer.starts_with('/')
            && !self.composer.contains(' ')
            && !self.composer.contains('\n')
        {
            let q = self.composer.to_ascii_lowercase();
            // FIXED (T50): `&q[1..]` sliced inside a multi-byte first
            // char (`/ä…`); `strip_prefix('/')` is boundary-safe. `q`
            // starts with `/` (composer gate above), so this matches.
            let q_tail = q.strip_prefix('/').unwrap_or(&q);
            let mut items: Vec<(String, String)> = SLASH_COMMANDS
                .iter()
                .filter(|(cmd, _)| cmd.starts_with(&q) || cmd.contains(q_tail))
                .take(8)
                .map(|(cmd, desc)| ((*cmd).to_owned(), (*desc).to_owned()))
                .collect();
            // User templates join the popup (built-ins shadow them).
            if items.len() < 8 {
                for tmpl in &self.user_commands {
                    let cmd = format!("/{}", tmpl.name);
                    if SLASH_COMMANDS
                        .iter()
                        .any(|(builtin, _)| builtin.trim_end() == cmd)
                    {
                        continue;
                    }
                    if cmd.starts_with(&q) || cmd.contains(q_tail) {
                        items.push((cmd, "user slash template".to_owned()));
                        if items.len() >= 8 {
                            break;
                        }
                    }
                }
            }
            return items;
        }
        let before: String = self.composer.chars().take(self.cursor).collect();
        if let Some(at_pos) = before.rfind('@') {
            // SAFETY-UTF8: `at_pos + 1` crosses the ASCII `@` per `rfind`.
            #[allow(clippy::string_slice)]
            let token = &before[at_pos + 1..];
            if !token.contains(char::is_whitespace) {
                let q = token
                    .strip_prefix("file:")
                    .unwrap_or(token)
                    .to_ascii_lowercase();
                let mut out: Vec<(String, String)> = self
                    .workspace_files
                    .iter()
                    .filter(|f| q.is_empty() || f.to_ascii_lowercase().contains(&q))
                    .take(7)
                    .map(|f| (format!("@file:{f}"), "workspace file".to_owned()))
                    .collect();
                for s in &self.skills {
                    if out.len() >= 9 {
                        break;
                    }
                    if q.is_empty() || s.name.to_ascii_lowercase().contains(&q) {
                        out.push((format!("@skill:{}", s.name), s.description.clone()));
                    }
                }
                return out;
            }
        }
        Vec::new()
    }

    /// Filtered palette indices matching `modal_query`.
    #[must_use]
    pub fn filtered_palette_indices(&self) -> Vec<usize> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        PALETTE_ITEMS
            .iter()
            .enumerate()
            .filter(|(_, (label, hint))| {
                q.is_empty()
                    || label.to_ascii_lowercase().contains(&q)
                    || hint.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Filtered provider indices matching `modal_query`.
    #[must_use]
    pub fn filtered_provider_indices(&self) -> Vec<usize> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        self.providers
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                q.is_empty()
                    || p.id.to_ascii_lowercase().contains(&q)
                    || p.name.to_ascii_lowercase().contains(&q)
                    || p.category.to_ascii_lowercase().contains(&q)
                    || p.status.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Filtered model entries `(model_id, provider_id)` matching `modal_query`.
    #[must_use]
    pub fn filtered_models(&self) -> Vec<(String, String)> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        let mut out: Vec<(String, String)> = self
            .available_models
            .iter()
            .filter(|(m, p)| {
                q.is_empty()
                    || m.to_ascii_lowercase().contains(&q)
                    || p.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        // Put active provider's models first so switching is fast.
        out.sort_by_key(|(_, p)| if p == &self.provider_slug { 0 } else { 1 });
        out
    }

    /// Filtered tools list matching `modal_query`.
    #[must_use]
    pub fn filtered_tools(&self) -> Vec<String> {
        let q = self.modal_query.trim().to_ascii_lowercase();
        self.tool_names
            .iter()
            .filter(|t| q.is_empty() || t.to_ascii_lowercase().contains(&q))
            .cloned()
            .collect()
    }

    /// Number of visible items in the active modal.
    #[must_use]
    pub fn modal_item_count(&self) -> usize {
        match self.active_modal {
            Some(ModalKind::Palette) => self.filtered_palette_indices().len(),
            Some(ModalKind::Providers) => self.filtered_provider_indices().len(),
            Some(ModalKind::Models) => self.filtered_models().len(),
            Some(ModalKind::Tools) => self.filtered_tools().len(),
            Some(ModalKind::Files) => self.filtered_files().len(),
            Some(ModalKind::Theme) => THEME_ITEMS.len(),
            Some(ModalKind::Hub(tab)) => self.filtered_hub_count(tab),
            Some(ModalKind::ProviderConnect | ModalKind::CustomProvider | ModalKind::Help)
            | None => 0,
        }
    }

    #[must_use]
    pub fn filtered_hub_count(&self, tab: HubTab) -> usize {
        let q = self.modal_query.trim().to_ascii_lowercase();
        match tab {
            HubTab::Plugins => self
                .plugins
                .iter()
                .filter(|p| {
                    q.is_empty()
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.description.to_ascii_lowercase().contains(&q)
                })
                .count(),
            HubTab::Skills => self
                .skills
                .iter()
                .filter(|s| {
                    q.is_empty()
                        || s.name.to_ascii_lowercase().contains(&q)
                        || s.description.to_ascii_lowercase().contains(&q)
                })
                .count(),
            HubTab::Memory => self
                .memories
                .iter()
                .filter(|m| {
                    q.is_empty()
                        || m.content.to_ascii_lowercase().contains(&q)
                        || m.kind.to_ascii_lowercase().contains(&q)
                })
                .count(),
            HubTab::Mcp => self
                .mcp_servers
                .iter()
                .filter(|m| q.is_empty() || m.name.to_ascii_lowercase().contains(&q))
                .count(),
            HubTab::Cron => self
                .schedules
                .iter()
                .filter(|s| {
                    q.is_empty()
                        || s.label.to_ascii_lowercase().contains(&q)
                        || s.cron.to_ascii_lowercase().contains(&q)
                })
                .count(),
        }
    }
}
