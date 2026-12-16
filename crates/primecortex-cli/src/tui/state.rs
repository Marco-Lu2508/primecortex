//! Pure TUI state machine (reducer): key, mouse and turn events in,
//! state transition + effects out. No terminal IO, no async, no ratatui —
//! the whole interaction contract is unit-testable headless.

use super::theme::{HubTab, ModalButton, TopMenuAction};
use primecortex_provider::catalog::{PROVIDER_CATALOG, find_provider, mask_key};
use primecortex_types::{Message, Session, SessionId};

/// One logical key press (mapped from crossterm by the runtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// Printable character (composer text or filter/shortcut letter).
    Char(char),
    /// Atomic bracketed paste text.
    Paste(String),
    /// Enter: submit the composer or confirm a selection.
    Enter,
    /// Backspace: delete one char before cursor.
    Backspace,
    /// Delete: delete char under cursor.
    Delete,
    /// Cursor left.
    Left,
    /// Cursor right.
    Right,
    /// Move to start of line.
    Home,
    /// Move to end of line.
    End,
    /// Select previous item / scroll up.
    Up,
    /// Select next item / scroll down.
    Down,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Ctrl-C / Ctrl-Q: quit (deny any pending approval, cancel any turn).
    CtrlC,
    /// Tab: cycle focus or fields.
    Tab,
    /// Shift-Tab: cycle focus or fields backwards.
    BackTab,
    /// Ctrl-T: toggle thinking visibility.
    CtrlT,
    /// Ctrl-K: toggle the command palette.
    CtrlK,
    /// Ctrl-P: open Providers & API Keys manager (`/connect`).
    CtrlP,
    /// Ctrl-M: open Models picker (`/models`).
    CtrlM,
    /// Ctrl-G: open Hermes Hub (Plugins, Skills, Memory, MCP, Cron).
    CtrlG,
    /// Ctrl-B: toggle left/right sidebars for zen chat mode.
    CtrlB,
    /// Ctrl-N: start a new session.
    CtrlN,
    /// Ctrl-E: open Workspace Files & Git Explorer (`/files`).
    CtrlE,
    /// Ctrl-O: toggle tool output expansion in chat.
    CtrlO,
    /// Ctrl-U: clear current input line / query.
    CtrlU,
    /// Ctrl-W: delete word backwards.
    CtrlW,
    /// Shift+Enter / Alt+Enter: insert a newline in the composer.
    ShiftEnter,
    /// F1: open Help & shortcuts modal.
    F1,
    /// F5: refresh sessions / hub data.
    F5,
    /// Escape: close modal / deny approval / cancel turn / return to composer.
    Esc,
    /// Decoder / IME / unknown events are ignored.
    Other,
}

/// Active overlay modal inside the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    Palette,
    Providers,
    ProviderConnect,
    CustomProvider,
    Models,
    Hub(HubTab),
    Files,
    Tools,
    Theme,
    Help,
}

/// What the reducer wants the runtime to do after a transition.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Run one turn with this exact composer text on the active session.
    SubmitTurn(String),
    /// Inject a live steering message into the running turn without cancelling.
    SteerTurn(String),
    /// Cancel the in-flight turn via its token.
    CancelTurn,
    /// Answer the pending approval (`true` = allow the gated tool).
    AnswerApproval(bool),
    /// Load the transcript of this session from the store and show it.
    LoadSession(SessionId),
    /// Refresh the session-list mirror from the store (`F5`).
    RefreshSessions,
    /// Create a fresh (empty) session view.
    NewSession,
    /// Fork the active session in the store.
    ForkSession(SessionId),
    /// Restore a filesystem checkpoint (`/undo` confirmed).
    RestoreCheckpoint {
        session_id: SessionId,
        checkpoint_id: String,
    },
    /// Delete a session from the store.
    DeleteSession(SessionId),
    /// Switch the model for subsequent turns (`/model <name>`).
    SetModel(String),
    /// Switch the reasoning effort for subsequent turns.
    SetReasoning(String),
    /// Switch the personality preset for subsequent turns.
    SetPersonality(String),
    /// Focus the session-list pane (`/sessions`).
    ShowSessions,
    /// Load Hub/Provider/Model data into the TUI state.
    RefreshHubData,
    /// Fetch live models (`GET /models`) for a provider slug.
    FetchProviderModels(String),
    /// Save provider credentials to `<data-dir>/providers.json` and optionally activate.
    SaveProvider {
        id: String,
        api_key: String,
        base_url: String,
        default_model: String,
        activate: bool,
    },
    /// Remove a saved provider credential from `<data-dir>/providers.json`.
    RemoveProvider(String),
    /// Activate a provider + model immediately.
    ActivateProviderModel { provider_id: String, model: String },
    /// Install a curated plugin from the catalog.
    PluginInstallCatalog(String),
    /// Enable/disable a plugin.
    PluginToggle { name: String, enabled: bool },
    /// Remove a user plugin from disk.
    PluginRemove(String),
    /// Install a curated skill template as a candidate skill.
    SkillInstallTemplate(String),
    /// Create a new custom candidate skill.
    SkillCreate { name: String, description: String },
    /// Remove a skill from disk.
    SkillRemove(String),
    /// Store a quick memory entry (`fact`) from the Hub modal.
    MemoryAdd { kind: String, text: String },
    /// Persist and apply a theme slug.
    SetTheme(String),
    /// Save and activate a user-defined custom provider.
    SaveCustomProvider {
        id: String,
        name: String,
        wire: String,
        base_url: String,
        api_key: String,
        default_model: String,
    },
    /// Create a new custom plugin manifest under `<data-dir>/plugins`.
    PluginCreate { name: String, description: String },
    /// Add an MCP server entry into `<data-dir>/mcp.toml`.
    McpAddServer {
        name: String,
        command_or_url: String,
    },
    /// Add a cron schedule job into `<data-dir>/schedule.json`.
    ScheduleAddJob {
        label: String,
        cron: String,
        prompt: String,
    },
    /// Load file preview for the Files Explorer modal.
    LoadFilePreview(String),
    /// Load `git diff` into the Files Explorer modal preview.
    LoadGitDiff,
    /// Compact the active session's conversation history to reclaim context budget.
    CompactSession,
    /// Copy the last assistant reply to the terminal clipboard via OSC-52.
    CopyLastReply,
    /// Refresh the live recursive subagent tree snapshot.
    RefreshSubagents,
    /// Stop a running subagent (and its descendant subtree) by id.
    StopSubagent(String),
    /// Export the current transcript to a markdown file in CWD.
    ExportTranscript,
    /// Quit the TUI (terminal already restored by the runtime).
    Quit,
}

/// One row in the transcript pane (user / assistant / tool / system).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptLine {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        status: String,
        args: String,
    },
    System(String),
    Thinking(String),
}

/// A gated-tool question waiting for `y`/`n` or click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    pub tool: String,
    pub arguments_summary: String,
}

/// A staged `/undo` waiting for the confirming `y` keypress
/// (mirrors the `pending_delete` confirm pattern).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUndo {
    /// Session whose checkpoint would be restored.
    pub session_id: SessionId,
    /// Checkpoint id staged by `/undo`.
    pub checkpoint_id: String,
}

/// Which pane the keyboard drives when no modal is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Composer,
    SessionList,
    Transcript,
}

/// Snapshot of a catalog provider shown in the Providers modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiProviderItem {
    pub id: String,
    pub name: String,
    pub category: String,
    pub wire: String,
    pub status: String,
    pub masked_key: String,
    pub base_url: String,
    pub default_model: String,
    pub note: String,
    pub active: bool,
    pub key_optional: bool,
}

/// Snapshot of a plugin shown in the Hub -> Plugins tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiPluginItem {
    pub name: String,
    pub version: String,
    pub description: String,
    pub installed: bool,
    pub enabled: bool,
    pub bundled: bool,
}

/// Snapshot of a skill shown in the Hub -> Skills tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiSkillItem {
    pub name: String,
    pub description: String,
    pub status: String,
    pub installed: bool,
}

/// Snapshot of a memory row shown in the Hub -> Memory tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiMemoryItem {
    pub id: String,
    pub kind: String,
    pub content: String,
}

/// Snapshot of an MCP server shown in the Hub -> MCP tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiMcpItem {
    pub name: String,
    pub transport: String,
    pub exposure: String,
}

/// Snapshot of a cron job shown in the Hub -> Cron tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiScheduleItem {
    pub label: String,
    pub cron: String,
    pub timezone: String,
    pub status: String,
}

/// Form state for the `/connect` (`ProviderConnect`) modal.
#[derive(Debug, Clone, Default)]
pub struct ConnectForm {
    pub provider_id: String,
    pub provider_name: String,
    pub note: String,
    pub key_optional: bool,
    pub api_key: String,
    pub base_url: String,
    pub default_model: String,
    /// Focused field: `0` = API Key, `1` = Base URL, `2` = Default Model.
    pub field: usize,
}

/// Form state for adding a custom provider (`ModalKind::CustomProvider`).
#[derive(Debug, Clone, Default)]
pub struct CustomProviderForm {
    pub id: String,
    pub wire_idx: usize,
    pub base_url: String,
    pub api_key: String,
    pub default_model: String,
    /// `0`=slug, `1`=wire, `2`=base_url, `3`=api_key, `4`=model
    pub field: usize,
}

impl CustomProviderForm {
    pub const WIRES: &[&str] = &["chat_completions", "responses", "messages", "gemini"];

    #[must_use]
    pub fn wire_str(&self) -> &'static str {
        Self::WIRES[self.wire_idx % Self::WIRES.len()]
    }
}

/// Inline create mode inside the Hermes Hub modal (`a` or `[+ New]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HubDraftKind {
    #[default]
    None,
    Plugin,
    Skill,
    Memory,
    Mcp,
    Cron,
}

/// Live slash commands offered in the composer `/` autocomplete popup.
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    (
        "/connect",
        "Connect any of 28 OpenCode providers or custom endpoint",
    ),
    ("/models", "Switch active model or fetch live /v1/models"),
    (
        "/hub",
        "Open Hermes Hub (Plugins, Skills, Memory, MCP, Cron)",
    ),
    ("/files", "Workspace file explorer & git status"),
    ("/plugins", "Browse, install & toggle plugins"),
    ("/skills", "Browse, install & create skills"),
    ("/memory", "Search & manage persistent knowledge base"),
    ("/mcp", "View & add MCP servers"),
    ("/schedule", "View & add cron jobs"),
    ("/theme", "Switch terminal color theme"),
    ("/sidebars", "Toggle sidebars (Zen mode)"),
    ("/new", "Start a new session"),
    ("/fork", "Fork current session"),
    ("/export", "Export current transcript as Markdown"),
    ("/compact", "Compact session context to save tokens"),
    ("/copy", "Copy last assistant reply (OSC-52 clipboard)"),
    ("/diff", "Show colored git diff in Files explorer"),
    ("/agents", "List recursive subagents (/agents stop <id>)"),
    ("/delete", "Delete active session"),
    ("/model ", "Set model directly: /model <id>"),
    ("/reasoning ", "Set effort: low|medium|high|max|none"),
    ("/personality ", "Set personality preset"),
    ("/tools", "Inspect active tools"),
    ("/permissions", "List loaded permission rules (read-only)"),
    (
        "/undo",
        "Restore latest checkpoint (files only; press y to confirm)",
    ),
    ("/redo", "Cancel a staged undo"),
    ("/clear", "Clear chat view"),
    ("/help", "Show all shortcuts & commands"),
    ("/quit", "Quit PrimeCortex"),
];

/// Interactive command palette actions (`Ctrl-K`).
pub const PALETTE_ITEMS: &[(&str, &str)] = &[
    ("New session", "Ctrl-N / /new"),
    ("Connect provider & API key", "Ctrl-P / /connect"),
    ("Switch model", "Ctrl-M / /models"),
    ("Open Hermes Hub (Plugins/Skills/Memory)", "Ctrl-G / /hub"),
    ("Workspace Files & Git Status", "Ctrl-E / /files"),
    ("Switch color theme", "/theme"),
    ("Toggle thinking blocks", "Ctrl-T"),
    ("Toggle tool outputs", "Ctrl-O"),
    ("Toggle sidebars (zen mode)", "Ctrl-B"),
    ("Switch to sessions pane", "Tab"),
    ("Refresh sessions & data", "F5"),
    ("List active tools", "/tools"),
    ("Clear chat view", "/clear"),
    ("Show help & shortcuts", "F1 / /help"),
    ("Quit PrimeCortex", "Ctrl-C"),
];

pub const THEME_ITEMS: &[(&str, &str)] = &[
    ("copper-graphite", "Copper Graphite (Default)"),
    ("tokyo-night", "Tokyo Night"),
    ("catppuccin", "Catppuccin Mocha"),
    ("gruvbox", "Gruvbox Dark"),
    ("monochrome", "Monochrome"),
];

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
    /// User slash-command templates (see `super::commands`),
    /// refreshed by the runtime at startup and on dispatch.
    pub user_commands: Vec<super::commands::UserCommand>,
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

    pub fn set_sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions;
        if self.selected >= self.sessions.len() {
            self.selected = self.sessions.len().saturating_sub(1);
        }
    }

    /// Reload user slash-command templates from `<data-dir>/commands`
    /// (always) and `<cwd>/.primecortex/commands` (trusted
    /// workspaces only); see [`super::commands`].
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
        self.user_commands = super::commands::load_user_commands(data_dir, cwd);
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
            let mut items: Vec<(String, String)> = SLASH_COMMANDS
                .iter()
                .filter(|(cmd, _)| cmd.starts_with(&q) || cmd.contains(&q[1..]))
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
                    if cmd.starts_with(&q) || cmd.contains(&q[1..]) {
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

    pub fn apply_key(&mut self, key: Key) -> Vec<Effect> {
        if self.quit {
            return Vec::new();
        }
        if matches!(key, Key::CtrlC) {
            self.quit = true;
            if self.pending_approval.take().is_some() {
                return vec![Effect::AnswerApproval(false), Effect::Quit];
            }
            if self.running {
                // CLI-6: stay `running` (now `cancelling`) until the
                // cancelled turn's TurnDone lands — submit stays blocked.
                self.cancelling = true;
                return vec![Effect::CancelTurn, Effect::Quit];
            }
            return vec![Effect::Quit];
        }
        if let Some(id) = self.pending_delete {
            self.pending_delete = None;
            return if matches!(key, Key::Char('y' | 'Y')) {
                vec![Effect::DeleteSession(id)]
            } else {
                self.lines
                    .push(TranscriptLine::System("delete cancelled".to_owned()));
                Vec::new()
            };
        }
        // Staged `/undo`: `y` confirms, any other key cancels —
        // except while typing a slash command (composer starts with
        // `/`), so `/redo` reaches the normal command path and
        // cancels the stage there.
        let typing_slash = self.composer.starts_with('/');
        if self.pending_undo.is_some() && !typing_slash && !matches!(key, Key::Char('/')) {
            let staged = self.pending_undo.take();
            return match (staged, key) {
                (Some(staged), Key::Char('y' | 'Y')) => {
                    self.undo_applied = true;
                    vec![Effect::RestoreCheckpoint {
                        session_id: staged.session_id,
                        checkpoint_id: staged.checkpoint_id,
                    }]
                }
                _ => {
                    self.lines
                        .push(TranscriptLine::System("undo cancelled".to_owned()));
                    Vec::new()
                }
            };
        }
        if self.pending_approval.is_some() {
            return match key {
                Key::Char('y' | 'Y') => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(true)]
                }
                Key::Char('n' | 'N') | Key::Esc => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(false)]
                }
                _ => Vec::new(),
            };
        }
        if let Key::Paste(text) = key {
            return self.apply_paste(&text);
        }

        // Global modal shortcuts
        match key {
            Key::CtrlK => {
                if self.active_modal == Some(ModalKind::Palette) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Palette);
            }
            Key::CtrlP => {
                if self.active_modal == Some(ModalKind::Providers) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Providers);
            }
            Key::CtrlM => {
                if self.active_modal == Some(ModalKind::Models) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Models);
            }
            Key::CtrlG => {
                if matches!(self.active_modal, Some(ModalKind::Hub(_))) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Hub(self.hub_tab));
            }
            Key::CtrlB => {
                self.show_sidebars = !self.show_sidebars;
                return Vec::new();
            }
            Key::CtrlN => {
                self.close_modal();
                self.start_new_session();
                return vec![Effect::NewSession];
            }
            Key::CtrlE => {
                if self.active_modal == Some(ModalKind::Files) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Files);
            }
            Key::CtrlO => {
                self.show_tool_outputs = !self.show_tool_outputs;
                let expanded = self.show_tool_outputs;
                for (_, exp) in self.tool_outputs.values_mut() {
                    *exp = expanded;
                }
                return Vec::new();
            }
            Key::F1 => {
                if self.active_modal == Some(ModalKind::Help) {
                    self.close_modal();
                    return Vec::new();
                }
                return self.open_modal(ModalKind::Help);
            }
            _ => {}
        }

        // Sync legacy `palette_open` flag if caller toggled it directly in tests.
        if self.palette_open && self.active_modal.is_none() {
            self.active_modal = Some(ModalKind::Palette);
        }

        if let Some(modal) = self.active_modal {
            return self.apply_key_modal(modal, key);
        }

        match self.focus {
            Focus::SessionList => self.apply_key_session_list(key),
            Focus::Transcript => self.apply_key_transcript(key),
            Focus::Composer => self.apply_key_composer(key),
        }
    }

    fn apply_paste(&mut self, raw: &str) -> Vec<Effect> {
        let clean: String = raw
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        let single_line: String = clean
            .chars()
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect();
        match self.active_modal {
            Some(ModalKind::ProviderConnect) => {
                match self.connect_form.field {
                    0 => self.connect_form.api_key.push_str(single_line.trim()),
                    1 => self.connect_form.base_url.push_str(single_line.trim()),
                    _ => self.connect_form.default_model.push_str(single_line.trim()),
                }
                Vec::new()
            }
            Some(ModalKind::CustomProvider) => {
                match self.custom_form.field {
                    0 => self.custom_form.id.push_str(single_line.trim()),
                    2 => self.custom_form.base_url.push_str(single_line.trim()),
                    3 => self.custom_form.api_key.push_str(single_line.trim()),
                    4 => self.custom_form.default_model.push_str(single_line.trim()),
                    _ => {}
                }
                Vec::new()
            }
            Some(ModalKind::Hub(_)) if self.hub_draft_kind != HubDraftKind::None => {
                self.hub_draft_input.push_str(&single_line);
                Vec::new()
            }
            Some(ModalKind::Hub(HubTab::Memory)) if self.memory_draft_mode => {
                self.memory_draft_text.push_str(&single_line);
                Vec::new()
            }
            Some(_) => {
                self.modal_query.push_str(&single_line);
                self.modal_selected = 0;
                Vec::new()
            }
            None => {
                self.focus = Focus::Composer;
                self.insert_str_at_cursor(&clean);
                self.autocomplete_selected = 0;
                Vec::new()
            }
        }
    }

    fn apply_key_modal(&mut self, modal: ModalKind, key: Key) -> Vec<Effect> {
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

    fn preview_selected_theme(&mut self) -> Vec<Effect> {
        if let Some((slug, _)) = THEME_ITEMS.get(self.modal_selected) {
            self.theme_slug = (*slug).to_owned();
            return vec![Effect::SetTheme(self.theme_slug.clone())];
        }
        Vec::new()
    }

    pub fn switch_hub_tab(&mut self, tab: HubTab) {
        self.hub_tab = tab;
        self.active_modal = Some(ModalKind::Hub(tab));
        self.modal_selected = 0;
        self.modal_scroll = 0;
        self.modal_status.clear();
    }

    fn activate_modal_selection(&mut self, modal: ModalKind) -> Vec<Effect> {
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

    fn start_hub_draft(&mut self) {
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

    fn apply_key_hub_draft(&mut self, key: Key) -> Vec<Effect> {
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

    fn apply_key_custom_provider(&mut self, key: Key) -> Vec<Effect> {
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

    fn submit_custom_provider(&mut self) -> Vec<Effect> {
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

    fn activate_hub_item(&mut self, tab: HubTab) -> Vec<Effect> {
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

    fn remove_selected_hub_item(&mut self) -> Vec<Effect> {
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

    fn apply_key_provider_connect(&mut self, key: Key) -> Vec<Effect> {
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

    fn submit_provider_connect(&mut self) -> Vec<Effect> {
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

    fn apply_autocomplete_item(&mut self, value: &str) {
        if value.starts_with('/') {
            self.composer = value.to_owned();
            self.cursor = self.composer.chars().count();
            self.autocomplete_selected = 0;
            return;
        }
        let before: String = self.composer.chars().take(self.cursor).collect();
        let after: String = self.composer.chars().skip(self.cursor).collect();
        if let Some(at_pos) = before.rfind('@') {
            let head = &before[..at_pos];
            self.composer = format!("{head}{value} {after}");
            self.cursor = format!("{head}{value} ").chars().count();
        }
        self.autocomplete_selected = 0;
    }

    fn apply_key_composer(&mut self, key: Key) -> Vec<Effect> {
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

    fn apply_key_session_list(&mut self, key: Key) -> Vec<Effect> {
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

    fn apply_key_transcript(&mut self, key: Key) -> Vec<Effect> {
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

    fn scroll_up(&mut self, key: Key) {
        let step = if matches!(key, Key::PageUp) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_add(step);
    }

    fn scroll_down(&mut self, key: Key) {
        let step = if matches!(key, Key::PageDown) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_sub(step);
    }

    fn insert_char(&mut self, c: char) {
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.insert(idx, c);
        self.cursor += 1;
    }

    fn insert_str_at_cursor(&mut self, text: &str) {
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.insert_str(idx, text);
        self.cursor += text.chars().count();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor - 1);
        self.composer.remove(idx);
        self.cursor -= 1;
    }

    fn delete_word_backwards(&mut self) {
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
        self.composer.replace_range(start..end, "");
        self.cursor = new_cursor;
    }

    fn delete_at_cursor(&mut self) {
        if self.cursor >= self.composer.chars().count() {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.remove(idx);
    }

    fn history_prev(&mut self) {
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

    fn history_next(&mut self) {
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

    fn try_slash_command(&mut self) -> Option<Vec<Effect>> {
        let text = self.composer.trim().to_owned();
        let rest = text.strip_prefix('/')?;
        let (command, arg) = match rest.split_once(char::is_whitespace) {
            Some((head, tail)) => (head, tail.trim()),
            None => (rest, ""),
        };
        let run_command = |state: &mut Self| -> Vec<Effect> {
            match command {
                "help" => {
                    state.clear_composer();
                    state
                        .lines
                        .push(TranscriptLine::System(SLASH_HELP.to_owned()));
                    Vec::new()
                }
                "new" => {
                    state.clear_composer();
                    state.start_new_session();
                    vec![Effect::NewSession]
                }
                "sessions" => {
                    state.clear_composer();
                    state.focus = Focus::SessionList;
                    vec![Effect::ShowSessions]
                }
                "connect" | "providers" => {
                    state.clear_composer();
                    if !arg.is_empty()
                        && let Some(spec) = find_provider(arg)
                    {
                        state.connect_form = ConnectForm {
                            provider_id: spec.id.to_owned(),
                            provider_name: spec.name.to_owned(),
                            note: spec.note.to_owned(),
                            key_optional: spec.key_optional,
                            api_key: String::new(),
                            base_url: spec.base_url.to_owned(),
                            default_model: spec.default_model.to_owned(),
                            field: 0,
                        };
                        state.active_modal = Some(ModalKind::ProviderConnect);
                        return vec![Effect::RefreshHubData];
                    }
                    state.open_modal(ModalKind::Providers)
                }
                "models" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Models)
                }
                "hub" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Hub(state.hub_tab))
                }
                "plugins" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Plugins;
                    state.open_modal(ModalKind::Hub(HubTab::Plugins))
                }
                "skills" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Skills;
                    state.open_modal(ModalKind::Hub(HubTab::Skills))
                }
                "memory" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Memory;
                    state.open_modal(ModalKind::Hub(HubTab::Memory))
                }
                "mcp" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Mcp;
                    state.open_modal(ModalKind::Hub(HubTab::Mcp))
                }
                "schedule" | "cron" => {
                    state.clear_composer();
                    state.hub_tab = HubTab::Cron;
                    state.open_modal(ModalKind::Hub(HubTab::Cron))
                }
                "files" => {
                    state.clear_composer();
                    state.open_modal(ModalKind::Files)
                }
                "export" => {
                    state.clear_composer();
                    vec![Effect::ExportTranscript]
                }
                "compact" => {
                    state.clear_composer();
                    vec![Effect::CompactSession]
                }
                "copy" => {
                    state.clear_composer();
                    vec![Effect::CopyLastReply]
                }
                "diff" => {
                    state.clear_composer();
                    let mut eff = state.open_modal(ModalKind::Files);
                    eff.push(Effect::LoadGitDiff);
                    eff
                }
                "agents" | "subagents" => {
                    state.clear_composer();
                    if let Some(id) = arg
                        .strip_prefix("stop ")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return vec![Effect::StopSubagent(id.to_owned())];
                    }
                    vec![Effect::RefreshSubagents]
                }
                "theme" => {
                    state.clear_composer();
                    if !arg.is_empty() {
                        state.theme_slug = arg.to_owned();
                        return vec![Effect::SetTheme(arg.to_owned())];
                    }
                    state.open_modal(ModalKind::Theme)
                }
                "sidebars" | "zen" => {
                    state.clear_composer();
                    state.show_sidebars = !state.show_sidebars;
                    Vec::new()
                }
                "fork" => match state.active_session {
                    Some(id) => {
                        state.clear_composer();
                        vec![Effect::ForkSession(id)]
                    }
                    None => {
                        state.clear_composer();
                        state.lines.push(TranscriptLine::System(
                            "no active session to fork yet — submit a prompt first".to_owned(),
                        ));
                        Vec::new()
                    }
                },
                "delete" => match state.active_session {
                    Some(id) => {
                        state.clear_composer();
                        state.pending_delete = Some(id);
                        state.lines.push(TranscriptLine::System(
                            "press y to delete this session, any other key cancels".to_owned(),
                        ));
                        Vec::new()
                    }
                    None => {
                        state.clear_composer();
                        state.lines.push(TranscriptLine::System(
                            "no active session to delete".to_owned(),
                        ));
                        Vec::new()
                    }
                },
                "undo" => {
                    state.clear_composer();
                    match state.active_session {
                        None => {
                            state.lines.push(TranscriptLine::System(
                                "no active session — nothing to undo".to_owned(),
                            ));
                        }
                        Some(id) => {
                            if state.cwd.is_empty() {
                                state.lines.push(TranscriptLine::System(
                                    "no checkpoints for this session yet".to_owned(),
                                ));
                            } else {
                                let store = primecortex_core::CheckpointStore::new(&state.cwd);
                                match store.latest(&id.to_string()) {
                                    Ok(Some(manifest)) => {
                                        state.pending_undo = Some(PendingUndo {
                                            session_id: id,
                                            checkpoint_id: manifest.id.clone(),
                                        });
                                        state.undo_applied = false;
                                        state.lines.push(TranscriptLine::System(format!(
                                            "press y to restore checkpoint {} (files only — the conversation is not rolled back), any other key or /redo cancels",
                                            manifest.id
                                        )));
                                    }
                                    Ok(None) => {
                                        state.lines.push(TranscriptLine::System(
                                            "no checkpoints for this session yet".to_owned(),
                                        ));
                                    }
                                    Err(e) => {
                                        state.lines.push(TranscriptLine::System(format!(
                                            "could not read checkpoints: {e}"
                                        )));
                                    }
                                }
                            }
                        }
                    }
                    Vec::new()
                }
                "redo" => {
                    state.clear_composer();
                    if state.pending_undo.take().is_some() {
                        state
                            .lines
                            .push(TranscriptLine::System("staged undo cancelled".to_owned()));
                    } else if state.undo_applied {
                        state
                            .lines
                            .push(TranscriptLine::System("undo already applied".to_owned()));
                    } else {
                        state
                            .lines
                            .push(TranscriptLine::System("nothing to redo".to_owned()));
                    }
                    Vec::new()
                }
                "model" => {
                    state.clear_composer();
                    if arg.is_empty() {
                        state.lines.push(TranscriptLine::System(format!(
                            "model: {} (usage: /model <name> or Ctrl-M)",
                            state.model
                        )));
                        Vec::new()
                    } else {
                        state.model = arg.to_owned();
                        state.lines.push(TranscriptLine::System(format!(
                            "model set to {arg} for subsequent turns"
                        )));
                        vec![Effect::SetModel(arg.to_owned())]
                    }
                }
                "reasoning" => {
                    state.clear_composer();
                    let info = primecortex_provider::models_dev::resolve_model_info(
                        None,
                        "",
                        &state.model,
                    );
                    let supported = &info.reasoning_levels;
                    if arg.is_empty() {
                        let avail = if supported.is_empty() {
                            "none (model does not support reasoning)".to_owned()
                        } else {
                            supported.join("|")
                        };
                        state.lines.push(TranscriptLine::System(format!(
                            "reasoning: {} (supported for {}: {})",
                            state.reasoning_effort, state.model, avail
                        )));
                        Vec::new()
                    } else if matches!(
                        arg,
                        "low" | "medium" | "high" | "xhigh" | "max" | "none" | "off" | "on"
                    ) {
                        if !supported.is_empty()
                            && !matches!(arg, "none" | "off")
                            && !supported.iter().any(|s| s == arg)
                        {
                            state.lines.push(TranscriptLine::System(format!(
                                "reasoning {arg:?} not supported by {} (allowed: {})",
                                state.model,
                                supported.join("|")
                            )));
                            Vec::new()
                        } else {
                            let canonical = if arg == "off" { "none" } else { arg };
                            state.reasoning_effort = canonical.to_owned();
                            state.lines.push(TranscriptLine::System(format!(
                                "reasoning effort set to {canonical} for subsequent turns"
                            )));
                            vec![Effect::SetReasoning(canonical.to_owned())]
                        }
                    } else {
                        state.lines.push(TranscriptLine::System(format!(
                            "unknown reasoning effort {arg:?} (allowed: {})",
                            if supported.is_empty() {
                                "low|medium|high|max|none".to_owned()
                            } else {
                                supported.join("|")
                            }
                        )));
                        Vec::new()
                    }
                }
                "personality" => {
                    state.clear_composer();
                    if arg.is_empty() {
                        state.lines.push(TranscriptLine::System(format!(
                            "personality: {} (usage: /personality <name>; default = built-in prompt, custom reads $PRIMECORTEX_PERSONALITY_FILE or ~/.config/primecortex/personality.md)",
                            state.personality
                        )));
                        Vec::new()
                    } else {
                        state.personality = arg.to_owned();
                        state.lines.push(TranscriptLine::System(format!(
                            "personality set to {arg} for subsequent turns"
                        )));
                        vec![Effect::SetPersonality(arg.to_owned())]
                    }
                }
                "tools" => {
                    state.clear_composer();
                    state.lines.push(TranscriptLine::System(format!(
                        "tools ({}): {}",
                        state.tool_names.len(),
                        state.tool_names.join(", ")
                    )));
                    Vec::new()
                }
                "permissions" => {
                    state.clear_composer();
                    if state.permission_lines.is_empty() {
                        state.lines.push(TranscriptLine::System(
                            "no permission rules loaded (read-only)".to_owned(),
                        ));
                    } else {
                        for line in state.permission_lines.clone() {
                            state.lines.push(TranscriptLine::System(line));
                        }
                    }
                    Vec::new()
                }
                "clear" => {
                    state.clear_composer();
                    state.lines.clear();
                    state.scroll = 0;
                    Vec::new()
                }
                "quit" | "exit" => {
                    state.clear_composer();
                    state.quit = true;
                    vec![Effect::Quit]
                }
                _ => {
                    // Built-ins matched first (above); user templates
                    // are the fallback. Refresh so templates added
                    // since startup are picked up, then expand.
                    state.refresh_user_commands();
                    match state
                        .user_commands
                        .iter()
                        .find(|tmpl| tmpl.name == command)
                        .cloned()
                    {
                        Some(tmpl) => {
                            let expansion = super::commands::expand_template(&tmpl.body, arg);
                            state.clear_composer();
                            if expansion.is_empty() {
                                state.lines.push(TranscriptLine::System(format!(
                                    "/{command} expanded to an empty prompt"
                                )));
                                Vec::new()
                            } else {
                                state.history.push(expansion.clone());
                                state.history_index = None;
                                state.history_draft.clear();
                                state.running = true;
                                state.scroll = 0;
                                state.lines.push(TranscriptLine::User(expansion.clone()));
                                state.lines.push(TranscriptLine::Assistant(String::new()));
                                vec![Effect::SubmitTurn(expansion)]
                            }
                        }
                        None => {
                            state.clear_composer();
                            state.lines.push(TranscriptLine::System(format!(
                                "unknown command /{command} — try /help"
                            )));
                            Vec::new()
                        }
                    }
                }
            }
        };
        // Any slash command other than /redo abandons a staged undo
        // (confirming/cancelling happens on the next keypress, but a
        // typed command is a deliberate move away from the stage).
        if command != "redo" {
            self.pending_undo = None;
        }
        if self.running {
            self.clear_composer();
            self.lines.push(TranscriptLine::System(
                "commands unavailable while a turn is running (Enter/Esc cancel)".to_owned(),
            ));
            return Some(Vec::new());
        }
        Some(run_command(self))
    }

    fn clear_composer(&mut self) {
        self.composer.clear();
        self.cursor = 0;
        self.history_index = None;
        self.history_draft.clear();
    }

    /// Handle one translated mouse event (wheel / clicks on menus, panes, modals, approvals).
    pub fn apply_mouse(&mut self, kind: MouseKind) -> Vec<Effect> {
        if self.quit {
            return Vec::new();
        }
        match kind {
            MouseKind::ScrollUp => {
                if self.active_modal.is_some() {
                    return self.apply_mouse(MouseKind::ModalScrollUp);
                }
                self.scroll_up_n(3);
                Vec::new()
            }
            MouseKind::ScrollDown => {
                if self.active_modal.is_some() {
                    return self.apply_mouse(MouseKind::ModalScrollDown);
                }
                self.scroll_down_n(3);
                Vec::new()
            }
            MouseKind::ScrollSessionsUp => {
                self.session_scroll = self.session_scroll.saturating_sub(2);
                Vec::new()
            }
            MouseKind::ScrollSessionsDown => {
                if self.session_scroll + 1 < self.sessions.len() {
                    self.session_scroll += 1;
                }
                Vec::new()
            }
            MouseKind::ModalScrollUp => {
                self.modal_selected = self.modal_selected.saturating_sub(1);
                if self.active_modal == Some(ModalKind::Palette) {
                    self.palette_selected = self.modal_selected;
                }
                Vec::new()
            }
            MouseKind::ModalScrollDown => {
                let count = self.modal_item_count();
                if self.modal_selected + 1 < count {
                    self.modal_selected += 1;
                    if self.active_modal == Some(ModalKind::Palette) {
                        self.palette_selected = self.modal_selected;
                    }
                }
                Vec::new()
            }
            MouseKind::ClickComposer => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            MouseKind::ClickTranscript => {
                self.focus = Focus::Transcript;
                Vec::new()
            }
            MouseKind::ClickSession(index) => {
                let Some(session) = self.sessions.get(index) else {
                    return Vec::new();
                };
                self.selected = index;
                self.focus = Focus::SessionList;
                if Some(session.id) != self.active_session {
                    vec![Effect::LoadSession(session.id)]
                } else {
                    Vec::new()
                }
            }
            MouseKind::ClickNewSessionBtn => {
                self.close_modal();
                self.start_new_session();
                vec![Effect::NewSession]
            }
            MouseKind::ClickDeleteSessionBtn => {
                if let Some(id) = self
                    .active_session
                    .or_else(|| self.selected_session().map(|s| s.id))
                {
                    self.pending_delete = Some(id);
                }
                Vec::new()
            }
            MouseKind::ClickApproval(allowed) => {
                if self.pending_approval.take().is_some() {
                    return vec![Effect::AnswerApproval(allowed)];
                }
                Vec::new()
            }
            MouseKind::ClickDeleteConfirm(yes) => {
                if let Some(id) = self.pending_delete.take()
                    && yes
                {
                    return vec![Effect::DeleteSession(id)];
                }
                Vec::new()
            }
            MouseKind::ClickTopMenu(action) => {
                if self.pending_approval.is_some() || self.pending_delete.is_some() {
                    return Vec::new();
                }
                match action {
                    TopMenuAction::NewSession => {
                        self.close_modal();
                        self.start_new_session();
                        vec![Effect::NewSession]
                    }
                    TopMenuAction::Providers => self.open_modal(ModalKind::Providers),
                    TopMenuAction::Models => self.open_modal(ModalKind::Models),
                    TopMenuAction::Hub => self.open_modal(ModalKind::Hub(self.hub_tab)),
                    TopMenuAction::Files => self.open_modal(ModalKind::Files),
                    TopMenuAction::Tools => self.open_modal(ModalKind::Tools),
                    TopMenuAction::Theme => self.open_modal(ModalKind::Theme),
                    TopMenuAction::Help => self.open_modal(ModalKind::Help),
                    TopMenuAction::Palette => self.open_modal(ModalKind::Palette),
                    TopMenuAction::ToggleSidebars => {
                        self.show_sidebars = !self.show_sidebars;
                        Vec::new()
                    }
                }
            }
            MouseKind::ClickHubTab(tab) => {
                self.switch_hub_tab(tab);
                Vec::new()
            }
            MouseKind::ClickModalField(field) => {
                if self.active_modal == Some(ModalKind::ProviderConnect) {
                    self.connect_form.field = field.min(2);
                } else if self.active_modal == Some(ModalKind::CustomProvider) {
                    if field == 1 && self.custom_form.field == 1 {
                        self.custom_form.wire_idx =
                            (self.custom_form.wire_idx + 1) % CustomProviderForm::WIRES.len();
                    }
                    self.custom_form.field = field.min(4);
                }
                Vec::new()
            }
            MouseKind::ClickToolRow(line_idx) => {
                self.focus = Focus::Transcript;
                if let Some((_, exp)) = self.tool_outputs.get_mut(&line_idx) {
                    *exp = !*exp;
                }
                Vec::new()
            }
            MouseKind::ClickAutocomplete(idx) => {
                let items = self.autocomplete_items();
                if let Some((val, _)) = items.get(idx) {
                    self.apply_autocomplete_item(val);
                    if val.starts_with('/')
                        && !val.ends_with(' ')
                        && let Some(effects) = self.try_slash_command()
                    {
                        return effects;
                    }
                }
                Vec::new()
            }
            MouseKind::ClickModalRow(row) => {
                let Some(modal) = self.active_modal else {
                    return Vec::new();
                };
                let count = self.modal_item_count();
                if row < count {
                    let same_row = self.modal_selected == row;
                    self.modal_selected = row;
                    if modal == ModalKind::Palette {
                        self.palette_selected = row;
                    }
                    if modal == ModalKind::Theme {
                        return self.preview_selected_theme();
                    }
                    if modal == ModalKind::Files {
                        return self.activate_modal_selection(ModalKind::Files);
                    }
                    // Single click in Palette / Models / Providers opens or executes immediately for snappy mouse UX.
                    if same_row
                        || matches!(
                            modal,
                            ModalKind::Palette | ModalKind::Providers | ModalKind::Models
                        )
                    {
                        return self.activate_modal_selection(modal);
                    }
                }
                Vec::new()
            }
            MouseKind::ClickModalButton(btn) => {
                let Some(modal) = self.active_modal else {
                    return Vec::new();
                };
                match btn {
                    ModalButton::Close => {
                        if matches!(
                            modal,
                            ModalKind::ProviderConnect | ModalKind::CustomProvider
                        ) {
                            self.active_modal = Some(ModalKind::Providers);
                            self.modal_status.clear();
                        } else {
                            self.close_modal();
                        }
                        Vec::new()
                    }
                    ModalButton::Primary => {
                        if modal == ModalKind::ProviderConnect {
                            self.submit_provider_connect()
                        } else if modal == ModalKind::CustomProvider {
                            self.submit_custom_provider()
                        } else {
                            self.activate_modal_selection(modal)
                        }
                    }
                    ModalButton::Secondary => {
                        if matches!(modal, ModalKind::Hub(_)) {
                            self.start_hub_draft();
                        } else if modal == ModalKind::Providers {
                            self.active_modal = Some(ModalKind::CustomProvider);
                            self.modal_status.clear();
                        } else if modal == ModalKind::Files {
                            let files = self.filtered_files();
                            if let Some(path) = files.get(self.modal_selected).cloned() {
                                self.insert_str_at_cursor(&format!("@file:{path} "));
                                self.close_modal();
                            }
                        }
                        Vec::new()
                    }
                    ModalButton::Danger => {
                        if modal == ModalKind::ProviderConnect {
                            let id = self.connect_form.provider_id.clone();
                            self.active_modal = Some(ModalKind::Providers);
                            return vec![Effect::RemoveProvider(id)];
                        }
                        if matches!(modal, ModalKind::Hub(HubTab::Plugins | HubTab::Skills)) {
                            return self.remove_selected_hub_item();
                        }
                        Vec::new()
                    }
                    ModalButton::Refresh => {
                        if matches!(modal, ModalKind::Models | ModalKind::Providers) {
                            self.modal_status = "fetching live models...".to_owned();
                            return vec![Effect::FetchProviderModels(self.provider_slug.clone())];
                        }
                        vec![Effect::RefreshHubData]
                    }
                }
            }
            MouseKind::ClickOutsideModal => {
                self.close_modal();
                Vec::new()
            }
        }
    }

    fn scroll_up_n(&mut self, step: usize) {
        self.scroll = self.scroll.saturating_add(step);
    }

    fn scroll_down_n(&mut self, step: usize) {
        self.scroll = self.scroll.saturating_sub(step);
    }

    pub fn apply_event(&mut self, event: TurnEvent) {
        match event {
            TurnEvent::TextDelta(delta) => {
                if let Some(line) = self
                    .lines
                    .iter_mut()
                    .rev()
                    .find(|l| matches!(l, TranscriptLine::Assistant(_)))
                {
                    if let TranscriptLine::Assistant(text) = line {
                        text.push_str(&delta);
                    }
                } else {
                    self.lines.push(TranscriptLine::Assistant(delta));
                }
                self.scroll = 0;
            }
            TurnEvent::ThinkingDelta(delta) => {
                let last_is_thinking =
                    matches!(self.lines.last(), Some(TranscriptLine::Thinking(_)));
                if last_is_thinking {
                    if let Some(TranscriptLine::Thinking(text)) = self.lines.last_mut() {
                        text.push_str(&delta);
                    }
                } else {
                    self.lines.push(TranscriptLine::Thinking(delta));
                }
                self.scroll = 0;
            }
            TurnEvent::ToolStarted { name, args_summary } => {
                self.lines.push(TranscriptLine::Tool {
                    name,
                    status: "running".to_owned(),
                    args: args_summary,
                });
                self.scroll = 0;
            }
            TurnEvent::ToolFinished { name, is_error } => {
                let status = if is_error { "error" } else { "ok" };
                for line in self.lines.iter_mut().rev() {
                    if let TranscriptLine::Tool {
                        name: n, status: s, ..
                    } = line
                        && *n == name
                        && s == "running"
                    {
                        *s = status.to_owned();
                        break;
                    }
                }
                self.scroll = 0;
            }
            TurnEvent::ToolOutput { name, output } => {
                if let Some((idx, _)) =
                    self.lines.iter().enumerate().rev().find(
                        |(_, l)| matches!(l, TranscriptLine::Tool { name: n, .. } if n == &name),
                    )
                {
                    self.tool_outputs
                        .insert(idx, (output, self.show_tool_outputs));
                }
                self.scroll = 0;
            }
            TurnEvent::SteerApplied(text) => {
                self.lines
                    .push(TranscriptLine::System(format!("[steer applied] {text}")));
                self.scroll = 0;
            }
            TurnEvent::WorkspaceFilesLoaded(files) => {
                self.workspace_files = files;
            }
            TurnEvent::FilePreviewLoaded {
                path,
                content,
                git_status,
            } => {
                self.file_preview_path = path;
                self.file_preview_content = content;
                self.file_git_status = git_status;
            }
            TurnEvent::UsageUpdated {
                prompt_tokens,
                completion_tokens,
                cached_tokens,
            } => {
                self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(prompt_tokens);
                self.total_completion_tokens = self
                    .total_completion_tokens
                    .saturating_add(completion_tokens);
                self.total_cached_tokens = self.total_cached_tokens.saturating_add(cached_tokens);
            }
            TurnEvent::SubagentsLoaded(items) => {
                self.subagents = items;
            }
            TurnEvent::ApprovalRequested {
                tool,
                arguments_summary,
            } => {
                self.pending_approval = Some(PendingApproval {
                    tool,
                    arguments_summary,
                });
            }
            TurnEvent::TurnFinished { summary } => {
                self.running = false;
                self.cancelling = false;
                if !summary.is_empty() {
                    self.last_usage = summary.clone();
                    self.lines.push(TranscriptLine::System(summary));
                }
                self.scroll = 0;
            }
            TurnEvent::TurnFailed { message } => {
                self.running = false;
                self.cancelling = false;
                self.lines
                    .push(TranscriptLine::System(format!("error: {message}")));
                self.scroll = 0;
            }
            TurnEvent::SessionsLoaded(sessions) => {
                self.set_sessions(sessions);
            }
            TurnEvent::SessionActivated { session_id } => {
                self.active_session = Some(session_id);
                if let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) {
                    self.selected = pos;
                }
            }
            TurnEvent::Notice(text) => {
                self.lines.push(TranscriptLine::System(text));
            }
            TurnEvent::LiveModelsFetched {
                provider_id,
                models,
                error,
            } => {
                if let Some(err) = error {
                    self.modal_status = format!("refresh failed: {err}");
                } else {
                    self.available_models.retain(|(_, p)| p != &provider_id);
                    let count = models.len();
                    for m in models {
                        self.available_models.push((m, provider_id.clone()));
                    }
                    self.modal_status = format!("loaded {count} models from {provider_id}");
                }
            }
            TurnEvent::HubDataLoaded {
                providers,
                plugins,
                skills,
                memories,
                mcp_servers,
                schedules,
            } => {
                self.providers = providers;
                self.plugins = plugins;
                self.skills = skills;
                self.memories = memories;
                self.mcp_servers = mcp_servers;
                self.schedules = schedules;
                let count = self.modal_item_count();
                if self.modal_selected >= count {
                    self.modal_selected = count.saturating_sub(1);
                }
            }
        }
    }
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new()
    }
}

fn byte_index_of_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Translated mouse event mapped via [`LayoutHitboxes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    ScrollUp,
    ScrollDown,
    ScrollSessionsUp,
    ScrollSessionsDown,
    ModalScrollUp,
    ModalScrollDown,
    ClickComposer,
    ClickTranscript,
    ClickSession(usize),
    ClickNewSessionBtn,
    ClickDeleteSessionBtn,
    ClickApproval(bool),
    ClickDeleteConfirm(bool),
    ClickTopMenu(TopMenuAction),
    ClickHubTab(HubTab),
    ClickModalRow(usize),
    ClickModalField(usize),
    ClickModalButton(ModalButton),
    ClickOutsideModal,
    ClickToolRow(usize),
    ClickAutocomplete(usize),
}

/// Help text printed by `/help`.
pub const SLASH_HELP: &str = "/help · /new · /connect [provider] · /models · /hub · /files · /diff · /agents [stop <id>] · /permissions · /undo · /redo · /compact · /copy · /plugins · /skills · /memory · /mcp · /schedule · /export · /theme · /sidebars · /sessions · /fork · /delete · /model <name> · /reasoning <effort> · /personality <name> · /tools · /clear · /quit — Ctrl-K palette · Ctrl-P providers · Ctrl-M models · Ctrl-G hub · Ctrl-E files · Ctrl-O tool outputs · Ctrl-B zen · Ctrl-T thinking · Shift+Enter newline";

/// Events arriving from the agent run or async hub tasks.
#[derive(Debug, Clone)]
pub enum TurnEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolStarted {
        name: String,
        args_summary: String,
    },
    ToolFinished {
        name: String,
        is_error: bool,
    },
    ToolOutput {
        name: String,
        output: String,
    },
    SteerApplied(String),
    WorkspaceFilesLoaded(Vec<String>),
    FilePreviewLoaded {
        path: String,
        content: String,
        git_status: String,
    },
    UsageUpdated {
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
    },
    SubagentsLoaded(Vec<primecortex_core::SubagentSnapshot>),
    ApprovalRequested {
        tool: String,
        arguments_summary: String,
    },
    TurnFinished {
        summary: String,
    },
    TurnFailed {
        message: String,
    },
    SessionsLoaded(Vec<Session>),
    SessionActivated {
        session_id: SessionId,
    },
    Notice(String),
    LiveModelsFetched {
        provider_id: String,
        models: Vec<String>,
        error: Option<String>,
    },
    HubDataLoaded {
        providers: Vec<TuiProviderItem>,
        plugins: Vec<TuiPluginItem>,
        skills: Vec<TuiSkillItem>,
        memories: Vec<TuiMemoryItem>,
        mcp_servers: Vec<TuiMcpItem>,
        schedules: Vec<TuiScheduleItem>,
    },
}

#[must_use]
pub fn messages_to_lines(messages: &[Message]) -> Vec<TranscriptLine> {
    use primecortex_types::{ContentPart, Role};
    let mut lines = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::User(text));
                }
            }
            Role::Assistant => {
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => {
                            lines.push(TranscriptLine::Assistant(text.clone()));
                        }
                        ContentPart::ToolCall {
                            name, arguments, ..
                        } => {
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: "ok".to_owned(),
                                args: compact_json(arguments),
                            });
                        }
                        ContentPart::Thinking { text } => {
                            if !text.trim().is_empty() {
                                lines.push(TranscriptLine::Thinking(text.clone()));
                            }
                        }
                        ContentPart::ToolResult { .. }
                        | ContentPart::Media { .. }
                        | ContentPart::ThoughtSignature { .. } => {}
                    }
                }
            }
            Role::Tool => {
                for part in &message.content {
                    if let ContentPart::ToolResult {
                        name,
                        is_error,
                        content,
                        ..
                    } = part
                    {
                        let status = if *is_error { "error" } else { "ok" };
                        let mut paired = false;
                        for line in lines.iter_mut().rev() {
                            if let TranscriptLine::Tool {
                                name: n, status: s, ..
                            } = line
                                && *n == *name
                                && s == "ok"
                            {
                                *s = status.to_owned();
                                paired = true;
                                break;
                            }
                        }
                        if !paired {
                            // E19: never print a transient vision
                            // blob (shared strip helper); the
                            // 80-char cap alone would leak its head.
                            let mut shown = content.clone();
                            crate::strip_vision_blob_from_value(&mut shown);
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: status.to_owned(),
                                args: compact_json(&shown),
                            });
                        }
                    }
                }
            }
            Role::System => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::System(text));
                }
            }
        }
    }
    lines
}

#[must_use]
pub fn compact_json(value: &serde_json::Value) -> String {
    match value.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => command.to_owned(),
        None => {
            let text = value.to_string();
            text.chars().take(80).collect()
        }
    }
}
