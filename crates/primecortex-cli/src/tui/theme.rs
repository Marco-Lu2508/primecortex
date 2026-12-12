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

/// Concrete palette used by the TUI renderer (multi-surface OpenCode/Hermes hierarchy).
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
    pub canvas_bg: Color,
    pub panel_bg: Color,
    pub card_bg: Color,
    pub user_bg: Color,
    pub code_bg: Color,
    pub keyword: Color,
    pub string: Color,
    pub number: Color,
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
            description: "PrimeCortex signature rust-copper & layered dark graphite",
            accent: Color::Rgb(217, 119, 75),
            accent_fg: Color::Rgb(16, 18, 22),
            brand: Color::Rgb(235, 238, 244),
            warn: Color::Rgb(229, 181, 103),
            ok: Color::Rgb(126, 201, 154),
            err: Color::Rgb(235, 111, 122),
            muted: Color::Rgb(126, 134, 150),
            border: Color::Rgb(48, 54, 66),
            surface: Color::Rgb(20, 23, 29),
            chip_bg: Color::Rgb(33, 38, 48),
            canvas_bg: Color::Rgb(13, 15, 20),
            panel_bg: Color::Rgb(18, 21, 27),
            card_bg: Color::Rgb(25, 29, 38),
            user_bg: Color::Rgb(34, 28, 26),
            code_bg: Color::Rgb(10, 12, 16),
            keyword: Color::Rgb(224, 138, 96),
            string: Color::Rgb(142, 209, 162),
            number: Color::Rgb(232, 190, 118),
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
            accent_fg: Color::Rgb(16, 18, 26),
            brand: Color::Rgb(208, 216, 248),
            warn: Color::Rgb(224, 175, 104),
            ok: Color::Rgb(158, 206, 106),
            err: Color::Rgb(247, 118, 142),
            muted: Color::Rgb(115, 122, 162),
            border: Color::Rgb(54, 61, 89),
            surface: Color::Rgb(22, 23, 33),
            chip_bg: Color::Rgb(36, 40, 59),
            canvas_bg: Color::Rgb(19, 20, 29),
            panel_bg: Color::Rgb(24, 26, 38),
            card_bg: Color::Rgb(31, 35, 53),
            user_bg: Color::Rgb(30, 36, 58),
            code_bg: Color::Rgb(15, 16, 23),
            keyword: Color::Rgb(187, 154, 247),
            string: Color::Rgb(158, 206, 106),
            number: Color::Rgb(255, 158, 100),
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
            accent_fg: Color::Rgb(17, 17, 27),
            brand: Color::Rgb(205, 214, 244),
            warn: Color::Rgb(249, 226, 175),
            ok: Color::Rgb(166, 227, 161),
            err: Color::Rgb(243, 139, 168),
            muted: Color::Rgb(127, 132, 156),
            border: Color::Rgb(69, 71, 90),
            surface: Color::Rgb(24, 24, 37),
            chip_bg: Color::Rgb(49, 50, 68),
            canvas_bg: Color::Rgb(17, 17, 27),
            panel_bg: Color::Rgb(24, 24, 37),
            card_bg: Color::Rgb(36, 39, 58),
            user_bg: Color::Rgb(42, 36, 58),
            code_bg: Color::Rgb(14, 14, 22),
            keyword: Color::Rgb(203, 166, 247),
            string: Color::Rgb(166, 227, 161),
            number: Color::Rgb(250, 179, 135),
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
            accent_fg: Color::Rgb(29, 32, 33),
            brand: Color::Rgb(235, 219, 178),
            warn: Color::Rgb(250, 189, 47),
            ok: Color::Rgb(184, 187, 38),
            err: Color::Rgb(251, 73, 52),
            muted: Color::Rgb(146, 131, 116),
            border: Color::Rgb(80, 73, 69),
            surface: Color::Rgb(35, 35, 35),
            chip_bg: Color::Rgb(60, 56, 54),
            canvas_bg: Color::Rgb(29, 32, 33),
            panel_bg: Color::Rgb(38, 38, 38),
            card_bg: Color::Rgb(50, 48, 47),
            user_bg: Color::Rgb(58, 48, 40),
            code_bg: Color::Rgb(22, 24, 25),
            keyword: Color::Rgb(251, 73, 52),
            string: Color::Rgb(184, 187, 38),
            number: Color::Rgb(211, 134, 155),
        }
    }

    #[must_use]
    pub const fn monochrome() -> Self {
        Self {
            kind: ThemeKind::Monochrome,
            slug: "monochrome",
            label: "Monochrome",
            description: "Minimal crisp grayscale for any terminal",
            accent: Color::Rgb(235, 235, 235),
            accent_fg: Color::Rgb(12, 12, 12),
            brand: Color::Rgb(240, 240, 240),
            warn: Color::Rgb(190, 190, 190),
            ok: Color::Rgb(225, 225, 225),
            err: Color::Rgb(165, 165, 165),
            muted: Color::Rgb(115, 115, 115),
            border: Color::Rgb(55, 55, 55),
            surface: Color::Rgb(18, 18, 18),
            chip_bg: Color::Rgb(36, 36, 36),
            canvas_bg: Color::Rgb(10, 10, 10),
            panel_bg: Color::Rgb(16, 16, 16),
            card_bg: Color::Rgb(26, 26, 26),
            user_bg: Color::Rgb(30, 30, 30),
            code_bg: Color::Rgb(6, 6, 6),
            keyword: Color::Rgb(230, 230, 230),
            string: Color::Rgb(195, 195, 195),
            number: Color::Rgb(210, 210, 210),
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
