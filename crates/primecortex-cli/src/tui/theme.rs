//! TUI color themes and exact rendered hitboxes for mouse interaction.
//!
//! `LayoutHitboxes` is populated by [`super::render::draw_with_hitboxes`] on
//! every frame so left clicks and mouse-wheel events resolve against the exact
//! terminal cells that were actually drawn (works identically over SSH, local
//! TTYs, and Windows Terminal at any window size).

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

/// Supported TUI themes (zero-emoji, high-contrast palettes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    CopperGraphite,
    TokyoNight,
    CatppuccinMocha,
    GruvboxDark,
    Monochrome,
}

/// Concrete palette used by the TUI renderer.
#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub kind: ThemeKind,
    pub slug: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub accent: Color,
    pub accent_fg: Color,
    pub brand: Color,
    pub warn: Color,
    pub ok: Color,
    pub err: Color,
    pub muted: Color,
    pub border: Color,
    pub surface: Color,
    pub chip_bg: Color,
}

impl ThemePalette {
    /// Look up by slug (defaults to `CopperGraphite`).
    #[must_use]
    pub fn by_slug(slug: &str) -> Self {
        match slug.trim().to_ascii_lowercase().as_str() {
            "tokyo-night" | "tokyo" => Self::tokyo_night(),
            "catppuccin" | "catppuccin-mocha" => Self::catppuccin_mocha(),
            "gruvbox" | "gruvbox-dark" => Self::gruvbox_dark(),
            "monochrome" | "mono" => Self::monochrome(),
            _ => Self::copper_graphite(),
        }
    }

    /// All selectable themes.
    #[must_use]
    pub fn all() -> [Self; 5] {
        [
            Self::copper_graphite(),
            Self::tokyo_night(),
            Self::catppuccin_mocha(),
            Self::gruvbox_dark(),
            Self::monochrome(),
        ]
    }

    #[must_use]
    pub const fn copper_graphite() -> Self {
        Self {
            kind: ThemeKind::CopperGraphite,
            slug: "copper-graphite",
            label: "Copper Graphite",
            description: "PrimeCortex signature rust-copper & dark graphite",
            accent: Color::Rgb(200, 109, 68),
            accent_fg: Color::White,
            brand: Color::White,
            warn: Color::Yellow,
            ok: Color::Green,
            err: Color::Red,
            muted: Color::DarkGray,
            border: Color::DarkGray,
            surface: Color::Rgb(28, 30, 34),
            chip_bg: Color::Rgb(42, 45, 52),
        }
    }

    #[must_use]
    pub const fn tokyo_night() -> Self {
        Self {
            kind: ThemeKind::TokyoNight,
            slug: "tokyo-night",
            label: "Tokyo Night",
            description: "Cool indigo-blue & cyan terminal palette",
            accent: Color::Rgb(122, 162, 247),
            accent_fg: Color::Black,
            brand: Color::Rgb(192, 202, 245),
            warn: Color::Rgb(224, 175, 104),
            ok: Color::Rgb(158, 206, 106),
            err: Color::Rgb(247, 118, 142),
            muted: Color::Rgb(115, 122, 162),
            border: Color::Rgb(65, 72, 104),
            surface: Color::Rgb(26, 27, 38),
            chip_bg: Color::Rgb(41, 46, 66),
        }
    }

    #[must_use]
    pub const fn catppuccin_mocha() -> Self {
        Self {
            kind: ThemeKind::CatppuccinMocha,
            slug: "catppuccin",
            label: "Catppuccin Mocha",
            description: "Warm mauve & pastel slate terminal palette",
            accent: Color::Rgb(203, 166, 247),
            accent_fg: Color::Black,
            brand: Color::Rgb(205, 214, 244),
            warn: Color::Rgb(249, 226, 175),
            ok: Color::Rgb(166, 227, 161),
            err: Color::Rgb(243, 139, 168),
            muted: Color::Rgb(127, 132, 156),
            border: Color::Rgb(88, 91, 112),
            surface: Color::Rgb(30, 30, 46),
            chip_bg: Color::Rgb(49, 50, 68),
        }
    }

    #[must_use]
    pub const fn gruvbox_dark() -> Self {
        Self {
            kind: ThemeKind::GruvboxDark,
            slug: "gruvbox",
            label: "Gruvbox Dark",
            description: "Retro warm amber, aqua & earth terminal palette",
            accent: Color::Rgb(254, 128, 25),
            accent_fg: Color::Black,
            brand: Color::Rgb(235, 219, 178),
            warn: Color::Rgb(250, 189, 47),
            ok: Color::Rgb(184, 187, 38),
            err: Color::Rgb(251, 73, 52),
            muted: Color::Rgb(146, 131, 116),
            border: Color::Rgb(80, 73, 69),
            surface: Color::Rgb(40, 40, 40),
            chip_bg: Color::Rgb(60, 56, 54),
        }
    }

    #[must_use]
    pub const fn monochrome() -> Self {
        Self {
            kind: ThemeKind::Monochrome,
            slug: "monochrome",
            label: "Monochrome",
            description: "Minimal crisp grayscale for any terminal",
            accent: Color::White,
            accent_fg: Color::Black,
            brand: Color::White,
            warn: Color::Gray,
            ok: Color::White,
            err: Color::Gray,
            muted: Color::DarkGray,
            border: Color::DarkGray,
            surface: Color::Black,
            chip_bg: Color::DarkGray,
        }
    }

    #[must_use]
    pub fn thinking(self) -> Style {
        Style::new().fg(self.muted).add_modifier(Modifier::DIM)
    }
}

/// Top menu bar clickable actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopMenuAction {
    NewSession,
    Providers,
    Models,
    Hub,
    Files,
    Tools,
    Theme,
    Help,
    Palette,
    ToggleSidebars,
}

/// Clickable tabs inside the Hermes Hub modal (`Ctrl-G`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubTab {
    Plugins,
    Skills,
    Memory,
    Mcp,
    Cron,
}

impl HubTab {
    /// All hub tabs in display order.
    #[must_use]
    pub const fn all() -> [Self; 5] {
        [
            Self::Plugins,
            Self::Skills,
            Self::Memory,
            Self::Mcp,
            Self::Cron,
        ]
    }

    /// Short title shown in the tab bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Plugins => "1:Plugins",
            Self::Skills => "2:Skills",
            Self::Memory => "3:Memory",
            Self::Mcp => "4:MCP",
            Self::Cron => "5:Cron",
        }
    }
}

/// Clickable buttons inside modals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalButton {
    Primary,
    Secondary,
    Danger,
    Refresh,
    Close,
}

/// Exact screen hitboxes updated on every draw pass.
#[derive(Debug, Clone, Default)]
pub struct LayoutHitboxes {
    pub top_buttons: Vec<(Rect, TopMenuAction)>,
    pub sessions_pane: Option<Rect>,
    pub session_new_btn: Option<Rect>,
    pub session_del_btn: Option<Rect>,
    pub session_items: Vec<(Rect, usize)>,
    pub transcript_pane: Option<Rect>,
    pub context_pane: Option<Rect>,
    pub context_actions: Vec<(Rect, TopMenuAction)>,
    pub composer_pane: Option<Rect>,
    pub approval_allow_btn: Option<Rect>,
    pub approval_deny_btn: Option<Rect>,
    pub delete_yes_btn: Option<Rect>,
    pub delete_no_btn: Option<Rect>,
    pub modal_rect: Option<Rect>,
    pub modal_tabs: Vec<(Rect, HubTab)>,
    pub modal_rows: Vec<(Rect, usize)>,
    pub modal_fields: Vec<(Rect, usize)>,
    pub modal_buttons: Vec<(Rect, ModalButton)>,
    pub autocomplete_rows: Vec<(Rect, usize)>,
    pub tool_rows: Vec<(Rect, usize)>,
}

impl LayoutHitboxes {
    pub fn clear(&mut self) {
        self.top_buttons.clear();
        self.sessions_pane = None;
        self.session_new_btn = None;
        self.session_del_btn = None;
        self.session_items.clear();
        self.transcript_pane = None;
        self.context_pane = None;
        self.context_actions.clear();
        self.composer_pane = None;
        self.approval_allow_btn = None;
        self.approval_deny_btn = None;
        self.delete_yes_btn = None;
        self.delete_no_btn = None;
        self.modal_rect = None;
        self.modal_tabs.clear();
        self.modal_rows.clear();
        self.modal_fields.clear();
        self.modal_buttons.clear();
        self.autocomplete_rows.clear();
        self.tool_rows.clear();
    }
}

/// True when `(col, row)` falls inside `rect`.
#[must_use]
pub fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}
