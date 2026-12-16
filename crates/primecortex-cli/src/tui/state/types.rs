//! Core state-machine types: keys, modals, effects, transcript lines.

use super::*;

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
