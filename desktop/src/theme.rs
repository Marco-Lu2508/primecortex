//! Native PrimeCortex design system (default: Copper Graphite).

use crate::types::ThemePreset;
use egui::{Color32, CornerRadius, Stroke, Style, Visuals};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub sidebar: Color32,
    pub card: Color32,
    pub card_alt: Color32,
    pub input: Color32,
    pub border: Color32,
    pub fg: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub err: Color32,
    pub dark: bool,
}

pub fn palette(preset: ThemePreset) -> Palette {
    match preset {
        ThemePreset::CopperGraphite => Palette {
            bg: Color32::from_rgb(0x0c, 0x0d, 0x10),
            sidebar: Color32::from_rgb(0x11, 0x13, 0x18),
            card: Color32::from_rgb(0x17, 0x1a, 0x22),
            card_alt: Color32::from_rgb(0x1e, 0x22, 0x2c),
            input: Color32::from_rgb(0x12, 0x14, 0x1a),
            border: Color32::from_rgb(0x28, 0x2d, 0x3a),
            fg: Color32::from_rgb(0xf2, 0xf3, 0xf5),
            muted: Color32::from_rgb(0x96, 0x9e, 0xb0),
            accent: Color32::from_rgb(0xd9, 0x8a, 0x5f),
            accent_hover: Color32::from_rgb(0xe5, 0x9d, 0x76),
            on_accent: Color32::from_rgb(0x14, 0x0e, 0x0b),
            ok: Color32::from_rgb(0x4e, 0xbe, 0x82),
            warn: Color32::from_rgb(0xe0, 0xad, 0x56),
            err: Color32::from_rgb(0xe2, 0x6b, 0x6b),
            dark: true,
        },
        ThemePreset::TokyoNight => Palette {
            bg: Color32::from_rgb(0x1a, 0x1b, 0x26),
            sidebar: Color32::from_rgb(0x16, 0x16, 0x1e),
            card: Color32::from_rgb(0x20, 0x23, 0x30),
            card_alt: Color32::from_rgb(0x29, 0x2e, 0x42),
            input: Color32::from_rgb(0x16, 0x16, 0x1e),
            border: Color32::from_rgb(0x33, 0x38, 0x4e),
            fg: Color32::from_rgb(0xc0, 0xca, 0xf5),
            muted: Color32::from_rgb(0x88, 0x91, 0xb4),
            accent: Color32::from_rgb(0x7a, 0xa2, 0xf7),
            accent_hover: Color32::from_rgb(0x96, 0xb8, 0xfc),
            on_accent: Color32::from_rgb(0x10, 0x13, 0x1f),
            ok: Color32::from_rgb(0x9e, 0xce, 0x6a),
            warn: Color32::from_rgb(0xe0, 0xaf, 0x68),
            err: Color32::from_rgb(0xf7, 0x76, 0x8e),
            dark: true,
        },
        ThemePreset::CatppuccinMocha => Palette {
            bg: Color32::from_rgb(0x1e, 0x1e, 0x2e),
            sidebar: Color32::from_rgb(0x18, 0x18, 0x25),
            card: Color32::from_rgb(0x25, 0x26, 0x38),
            card_alt: Color32::from_rgb(0x31, 0x32, 0x44),
            input: Color32::from_rgb(0x18, 0x18, 0x25),
            border: Color32::from_rgb(0x45, 0x47, 0x5a),
            fg: Color32::from_rgb(0xcd, 0xd6, 0xf4),
            muted: Color32::from_rgb(0x93, 0x99, 0xb2),
            accent: Color32::from_rgb(0xfa, 0xb3, 0x87),
            accent_hover: Color32::from_rgb(0xf9, 0xc3, 0xa0),
            on_accent: Color32::from_rgb(0x18, 0x18, 0x25),
            ok: Color32::from_rgb(0xa6, 0xe3, 0xa1),
            warn: Color32::from_rgb(0xf9, 0xe2, 0xaf),
            err: Color32::from_rgb(0xf3, 0x8b, 0xa8),
            dark: true,
        },
        ThemePreset::PaperLight => Palette {
            bg: Color32::from_rgb(0xf6, 0xf4, 0xf0),
            sidebar: Color32::from_rgb(0xee, 0xeb, 0xe5),
            card: Color32::from_rgb(0xff, 0xff, 0xff),
            card_alt: Color32::from_rgb(0xf0, 0xed, 0xe7),
            input: Color32::from_rgb(0xff, 0xff, 0xff),
            border: Color32::from_rgb(0xd8, 0xd3, 0xc9),
            fg: Color32::from_rgb(0x1c, 0x19, 0x17),
            muted: Color32::from_rgb(0x63, 0x5d, 0x55),
            accent: Color32::from_rgb(0xb8, 0x5d, 0x33),
            accent_hover: Color32::from_rgb(0x9f, 0x4c, 0x27),
            on_accent: Color32::from_rgb(0xff, 0xff, 0xff),
            ok: Color32::from_rgb(0x1f, 0x7a, 0x4b),
            warn: Color32::from_rgb(0x9a, 0x67, 0x00),
            err: Color32::from_rgb(0xb9, 0x38, 0x38),
            dark: false,
        },
    }
}

pub fn apply_theme(ctx: &egui::Context, preset: ThemePreset) {
    let p = palette(preset);
    let mut visuals = if p.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.panel_fill = p.bg;
    visuals.window_fill = p.card;
    visuals.extreme_bg_color = p.input;
    visuals.faint_bg_color = p.card_alt;
    visuals.override_text_color = Some(p.fg);
    visuals.selection.bg_fill = p.accent.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0_f32, p.accent);
    visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    visuals.window_corner_radius = CornerRadius::same(12);

    visuals.widgets.noninteractive.bg_fill = p.card;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.fg);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = p.card_alt;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.fg);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = p.card_alt.gamma_multiply(1.15);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.fg);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = p.accent;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, p.on_accent);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    let mut style = Style {
        visuals,
        ..Default::default()
    };
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.spacing.interact_size.y = 30.0;
    ctx.set_style(style);
}
