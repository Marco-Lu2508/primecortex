//! Shared data models and UI events between async workers and the native egui app.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Chat,
    Browser,
    Voice,
    Workspace,
    LoopsAndDlq,
    ControlPlane,
    SafetyAndMeetings,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemePreset {
    #[default]
    CopperGraphite,
    TokyoNight,
    CatppuccinMocha,
    PaperLight,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 4] = [
        ThemePreset::CopperGraphite,
        ThemePreset::TokyoNight,
        ThemePreset::CatppuccinMocha,
        ThemePreset::PaperLight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemePreset::CopperGraphite => "Copper Graphite",
            ThemePreset::TokyoNight => "Tokyo Night",
            ThemePreset::CatppuccinMocha => "Catppuccin Mocha",
            ThemePreset::PaperLight => "Paper Light",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopConfig {
    pub server_url: String,
    pub bearer_token: String,
    pub theme: ThemePreset,
    pub split_browser: bool,
    pub browser_id: String,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            server_url: "http://127.0.0.1:8765".to_owned(),
            bearer_token: String::new(),
            theme: ThemePreset::CopperGraphite,
            split_browser: true,
            browser_id: "shared".to_owned(),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub updated_at: String,
    pub message_count: usize,
}

#[derive(Debug, Clone)]
pub enum ChatRole {
    User,
    Assistant,
}

#[derive(Debug, Clone)]
pub struct ToolCard {
    pub tool: String,
    pub arguments: String,
    pub finished: bool,
    pub is_error: bool,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct ApprovalPrompt {
    pub approval_id: String,
    pub tool: String,
    pub arguments: String,
    pub decided: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ChatItem {
    pub role: ChatRole,
    pub text: String,
    pub thinking: String,
    pub tools: Vec<ToolCard>,
    pub approval: Option<ApprovalPrompt>,
    pub show_thinking: bool,
}

#[derive(Debug, Clone, Default)]
pub struct BrowserMeta {
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct BrowserFrame {
    pub rgba: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum BrowserCommand {
    Mouse {
        kind: String,
        x: f64,
        y: f64,
        button: String,
        buttons: u32,
        click_count: u32,
        delta_x: f64,
        delta_y: f64,
    },
    Key {
        kind: String,
        key: String,
        text: Option<String>,
        modifiers: u32,
    },
    InsertText(String),
    Navigate(String),
    Action(String),
    Resize {
        width: u32,
        height: u32,
        dpr: f64,
    },
    Disconnect,
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum AppEvent {
    Health {
        ok: bool,
        provider: String,
        model: String,
        token_required: bool,
        error: Option<String>,
    },
    Sessions(Vec<SessionSummary>),
    SessionLoaded {
        id: String,
        title: String,
        items: Vec<ChatItem>,
    },
    SessionCreated {
        id: String,
        title: String,
    },
    SessionDeleted(String),
    // Chat streaming events
    StreamTextDelta(String),
    StreamThinkingDelta(String),
    StreamToolStarted {
        tool: String,
        arguments: String,
    },
    StreamToolFinished {
        tool: String,
        is_error: bool,
    },
    StreamToolResult {
        tool: String,
        is_error: bool,
        preview: String,
    },
    StreamApproval {
        approval_id: String,
        tool: String,
        arguments: String,
    },
    StreamDone {
        stop_reason: String,
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    StreamError(String),
    // Browser events
    BrowserStatus {
        available: bool,
        running: bool,
        message: String,
    },
    BrowserConnected(bool),
    BrowserFrame(BrowserFrame),
    BrowserMeta(BrowserMeta),
    BrowserError(String),
    // Data panels
    Loops(serde_json::Value),
    Dlq(serde_json::Value),
    ControlPlane(serde_json::Value),
    AuditVerify(serde_json::Value),
    DlpResult(serde_json::Value),
    MeetingResult(serde_json::Value),
    Providers(Vec<serde_json::Value>),
    McpServers(Vec<serde_json::Value>),
    Skills(Vec<serde_json::Value>),
    Tools(Vec<String>),
    Contacts(Vec<serde_json::Value>),
    Tasks(Vec<serde_json::Value>),
    Toast(String),
}
