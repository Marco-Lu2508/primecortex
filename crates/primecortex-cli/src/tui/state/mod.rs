//! Pure TUI state machine (reducer): key, mouse and turn events in,
//! state transition + effects out. No terminal IO, no async, no ratatui —
//! the whole interaction contract is unit-testable headless.
//!
//! Split by concern (C17): `types`/`items` hold the vocabulary,
//! `session`/`filtered` lifecycle and lists, `keys`/`modal_keys`/
//! `hub`/`connect`/`composer`/`edit`/`nav` key handling, `slash`/
//! `slash_arms` slash commands, `activation` selection activation,
//! `mouse`/`events` mouse and turn events, `transcript` rendering
//! helpers. `TuiState` itself lives here.

use super::theme::{HubTab, ModalButton, TopMenuAction};
use primecortex_provider::catalog::{PROVIDER_CATALOG, find_provider, mask_key};
use primecortex_types::{Message, Session, SessionId};

mod activation;
mod composer;
mod connect;
mod edit;
mod events;
mod filtered;
mod hub;
mod items;
mod keys;
mod modal_keys;
mod mouse;
mod nav;
mod session;
mod slash;
mod slash_arms;
mod transcript;
mod types;

pub use events::TurnEvent;
pub use items::{
    ConnectForm, CustomProviderForm, HubDraftKind, PALETTE_ITEMS, SLASH_COMMANDS, SLASH_HELP,
    THEME_ITEMS, TuiMcpItem, TuiMemoryItem, TuiPluginItem, TuiProviderItem, TuiScheduleItem,
    TuiSkillItem,
};
pub(crate) use transcript::byte_index_of_char;
pub use transcript::{compact_json, messages_to_lines};
pub use types::{
    Effect, Focus, Key, ModalKind, MouseKind, PendingApproval, PendingUndo, TranscriptLine,
};

/// Overall TUI state.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub sessions: Vec<Session>,
    pub selected: usize,
    pub session_scroll: usize,
    pub active_session: Option<SessionId>,
    pub lines: Vec<TranscriptLine>,
    pub composer: String,
    pub cursor: usize,
    pub running: bool,
    /// A cancel was requested but the turn's `TurnDone` has not
    /// landed yet (CLI-6): submit is blocked so a second turn can
    /// never start on the history the first turn took.
    pub cancelling: bool,
    pub pending_approval: Option<PendingApproval>,
    pub focus: Focus,
    pub scroll: usize,
    pub quit: bool,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub history_draft: String,
    pub show_thinking: bool,
    pub show_sidebars: bool,
    pub pending_delete: Option<SessionId>,
    /// Staged `/undo` awaiting confirmation.
    pub pending_undo: Option<PendingUndo>,
    /// Whether the last confirmed `/undo` was already applied
    /// (drives the `/redo` "undo already applied" line).
    pub undo_applied: bool,
    pub tool_names: Vec<String>,
    pub provider_slug: String,
    pub provider_key_status: String,
    pub model: String,
    pub reasoning_effort: String,
    pub personality: String,
    pub cwd: String,
    pub profile: String,
    pub last_usage: String,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_cached_tokens: u64,
    pub subagents: Vec<primecortex_core::SubagentSnapshot>,
    pub theme_slug: String,
    /// Legacy mirror kept true iff `active_modal == Some(ModalKind::Palette)` for test compatibility.
    pub palette_open: bool,
    /// Legacy mirror for `Palette` selection.
    pub palette_selected: usize,
    pub active_modal: Option<ModalKind>,
    pub modal_selected: usize,
    pub modal_scroll: usize,
    pub modal_query: String,
    pub modal_status: String,
    pub hub_tab: HubTab,
    pub memory_draft_mode: bool,
    pub memory_draft_text: String,
    pub hub_draft_kind: HubDraftKind,
    pub hub_draft_input: String,
    pub connect_form: ConnectForm,
    pub custom_form: CustomProviderForm,
    pub autocomplete_selected: usize,
    pub workspace_files: Vec<String>,
    pub file_preview_path: String,
    pub file_preview_content: String,
    pub file_git_status: String,
    pub tool_outputs: std::collections::BTreeMap<usize, (String, bool)>,
    pub show_tool_outputs: bool,
    pub providers: Vec<TuiProviderItem>,
    pub available_models: Vec<(String, String)>,
    pub plugins: Vec<TuiPluginItem>,
    pub skills: Vec<TuiSkillItem>,
    pub memories: Vec<TuiMemoryItem>,
    pub mcp_servers: Vec<TuiMcpItem>,
    pub schedules: Vec<TuiScheduleItem>,
    /// Data dir (`<data-dir>`); set by the runtime. Source of
    /// `/permissions` rules and data-dir slash templates.
    pub data_dir: String,
    /// Rendered `/permissions` lines, populated by the runtime at
    /// startup from `PolicyRuleSet::sourced_rules()` (read-only).
    pub permission_lines: Vec<String>,
    /// User slash-command templates (see `crate::tui::commands`),
    /// refreshed by the runtime at startup and on dispatch.
    pub user_commands: Vec<crate::tui::commands::UserCommand>,
}

impl TuiState {
    #[must_use]
    pub fn new() -> Self {
        let default_providers = PROVIDER_CATALOG
            .iter()
            .map(|spec| TuiProviderItem {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                category: spec.category.label().to_owned(),
                wire: spec.wire.as_str().to_owned(),
                status: if spec.key_optional {
                    "local-opt".to_owned()
                } else {
                    "unset".to_owned()
                },
                masked_key: String::new(),
                base_url: spec.base_url.to_owned(),
                default_model: spec.default_model.to_owned(),
                note: spec.note.to_owned(),
                active: false,
                key_optional: spec.key_optional,
            })
            .collect();
        let default_models = PROVIDER_CATALOG
            .iter()
            .flat_map(|spec| {
                spec.models
                    .iter()
                    .map(move |m| ((*m).to_owned(), spec.id.to_owned()))
            })
            .collect();
        Self {
            sessions: Vec::new(),
            selected: 0,
            session_scroll: 0,
            active_session: None,
            lines: Vec::new(),
            composer: String::new(),
            cursor: 0,
            running: false,
            cancelling: false,
            pending_approval: None,
            focus: Focus::Composer,
            scroll: 0,
            quit: false,
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            show_thinking: true,
            show_sidebars: true,
            pending_delete: None,
            pending_undo: None,
            undo_applied: false,
            tool_names: Vec::new(),
            provider_slug: "fake".to_owned(),
            provider_key_status: "offline".to_owned(),
            model: String::new(),
            reasoning_effort: String::new(),
            personality: "default".to_owned(),
            cwd: String::new(),
            profile: "smart".to_owned(),
            last_usage: String::new(),
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            total_cached_tokens: 0,
            subagents: Vec::new(),
            theme_slug: "copper-graphite".to_owned(),
            palette_open: false,
            palette_selected: 0,
            active_modal: None,
            modal_selected: 0,
            modal_scroll: 0,
            modal_query: String::new(),
            modal_status: String::new(),
            hub_tab: HubTab::Plugins,
            memory_draft_mode: false,
            memory_draft_text: String::new(),
            hub_draft_kind: HubDraftKind::None,
            hub_draft_input: String::new(),
            connect_form: ConnectForm::default(),
            custom_form: CustomProviderForm {
                base_url: "http://127.0.0.1:8000/v1".to_owned(),
                default_model: "default".to_owned(),
                ..CustomProviderForm::default()
            },
            autocomplete_selected: 0,
            workspace_files: Vec::new(),
            file_preview_path: String::new(),
            file_preview_content: String::new(),
            file_git_status: String::new(),
            tool_outputs: std::collections::BTreeMap::new(),
            show_tool_outputs: false,
            providers: default_providers,
            available_models: default_models,
            plugins: Vec::new(),
            skills: Vec::new(),
            memories: Vec::new(),
            mcp_servers: Vec::new(),
            schedules: Vec::new(),
            data_dir: String::new(),
            permission_lines: Vec::new(),
            user_commands: Vec::new(),
        }
    }
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new()
    }
}
