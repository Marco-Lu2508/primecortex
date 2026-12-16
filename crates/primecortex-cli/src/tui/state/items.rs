//! Hub item rows, connect forms and palette/theme constants.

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

pub const SLASH_HELP: &str = "/help · /new · /connect [provider] · /models · /hub · /files · /diff · /agents [stop <id>] · /permissions · /undo · /redo · /compact · /copy · /plugins · /skills · /memory · /mcp · /schedule · /export · /theme · /sidebars · /sessions · /fork · /delete · /model <name> · /reasoning <effort> · /personality <name> · /tools · /clear · /quit — Ctrl-K palette · Ctrl-P providers · Ctrl-M models · Ctrl-G hub · Ctrl-E files · Ctrl-O tool outputs · Ctrl-B zen · Ctrl-T thinking · Shift+Enter newline";
