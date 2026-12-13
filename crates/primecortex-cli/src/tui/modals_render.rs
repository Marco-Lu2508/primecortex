//! Modal overlay rendering for `primecortex tui`:
//! Command Palette, Providers & API Keys, Provider Connect Wizard,
//! Model Picker, Hermes Hub (Plugins/Skills/Memory/MCP/Cron),
//! Tools Inspector, Theme Switcher, and Help.

use super::state::{
    CustomProviderForm, HubDraftKind, ModalKind, PALETTE_ITEMS, THEME_ITEMS, TuiMcpItem,
    TuiMemoryItem, TuiPluginItem, TuiScheduleItem, TuiSkillItem, TuiState,
};
use super::theme::{HubTab, LayoutHitboxes, ModalButton, ThemePalette};
use primecortex_provider::catalog::mask_key;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};

/// Render the active overlay modal and record all clickable hitboxes.
pub fn draw_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    modal: ModalKind,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    match modal {
        ModalKind::Palette => draw_palette_modal(frame, state, area, pal, hb),
        ModalKind::Providers => draw_providers_modal(frame, state, area, pal, hb),
        ModalKind::ProviderConnect => draw_provider_connect_modal(frame, state, area, pal, hb),
        ModalKind::CustomProvider => draw_custom_provider_modal(frame, state, area, pal, hb),
        ModalKind::Models => draw_models_modal(frame, state, area, pal, hb),
        ModalKind::Hub(tab) => draw_hub_modal(frame, state, tab, area, pal, hb),
        ModalKind::Files => draw_files_modal(frame, state, area, pal, hb),
        ModalKind::Tools => draw_tools_modal(frame, state, area, pal, hb),
        ModalKind::Theme => draw_theme_modal(frame, state, area, pal, hb),
        ModalKind::Help => draw_help_modal(frame, area, pal, hb),
    }
}

fn centered_rect(area: Rect, max_w: u16, max_h: u16) -> Rect {
    let w = area
        .width
        .saturating_sub(4)
        .clamp(20, max_w)
        .min(area.width);
    let h = area
        .height
        .saturating_sub(2)
        .clamp(8, max_h)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn draw_filter_bar(
    frame: &mut Frame<'_>,
    query: &str,
    placeholder: &str,
    area: Rect,
    pal: ThemePalette,
) {
    let spans = if query.is_empty() {
        vec![
            Span::styled(
                " Filter: ",
                Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(placeholder.to_owned(), Style::new().fg(pal.muted)),
        ]
    } else {
        vec![
            Span::styled(
                " Filter: ",
                Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(query.to_owned(), Style::new().fg(pal.brand)),
            Span::styled("_", Style::new().fg(pal.accent)),
        ]
    };
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::new().bg(pal.surface)),
        area,
    );
}

fn draw_button_row(
    frame: &mut Frame<'_>,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
    buttons: &[(&str, ModalButton, Color)],
    status: &str,
) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut x = area.x.saturating_add(1);
    spans.push(Span::raw(" "));
    for (label, kind, color) in buttons {
        let chip = format!("[ {label} ]");
        let w = chip.chars().count() as u16;
        hb.modal_buttons.push((Rect::new(x, area.y, w, 1), *kind));
        spans.push(Span::styled(
            chip,
            Style::new()
                .fg(color.to_owned())
                .bg(pal.chip_bg)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
        x = x.saturating_add(w + 1);
    }
    if !status.is_empty() {
        spans.push(Span::styled(
            format!(" {status}"),
            Style::new().fg(pal.warn),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_scrolled_list(
    frame: &mut Frame<'_>,
    list_area: Rect,
    rows: Vec<ListItem<'static>>,
    selected: usize,
    total_count: usize,
    hb: &mut LayoutHitboxes,
) {
    let viewport = usize::from(list_area.height).max(1);
    let offset = if selected >= viewport {
        selected + 1 - viewport
    } else {
        0
    };
    let visible: Vec<ListItem<'static>> = rows.into_iter().skip(offset).take(viewport).collect();
    for i in 0..visible.len().min(total_count.saturating_sub(offset)) {
        hb.modal_rows.push((
            Rect::new(
                list_area.x,
                list_area.y.saturating_add(i as u16),
                list_area.width,
                1,
            ),
            offset + i,
        ));
    }
    frame.render_widget(List::new(visible), list_area);
}

fn draw_palette_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 64, 19);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Command Palette (Enter/Click: run, Esc: close) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(inner);
    draw_filter_bar(
        frame,
        &state.modal_query,
        "type to filter actions...",
        parts[0],
        pal,
    );

    let filtered = state.filtered_palette_indices();
    let count = filtered.len();
    let rows: Vec<ListItem<'static>> = filtered
        .iter()
        .enumerate()
        .map(|(vis_i, &idx)| {
            let (label, hint) = PALETTE_ITEMS[idx];
            let style = if vis_i == state.modal_selected {
                Style::new()
                    .fg(pal.accent_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(pal.brand)
            };
            let w_label = parts[1].width.saturating_sub(22) as usize;
            ListItem::new(format!(
                " {:<w$} {}",
                truncate(label, w_label),
                hint,
                w = w_label.max(12)
            ))
            .style(style)
        })
        .collect();
    render_scrolled_list(frame, parts[1], rows, state.modal_selected, count, hb);
    draw_button_row(
        frame,
        parts[2],
        pal,
        hb,
        &[
            ("Run", ModalButton::Primary, pal.ok),
            ("Close", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn draw_providers_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 86, 24);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Providers & API Keys — OpenCode Catalog (Enter/Click: connect, r: fetch models) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(inner);
    draw_filter_bar(
        frame,
        &state.modal_query,
        "search 28 providers (anthropic, openai, openrouter, groq, ollama...)",
        parts[0],
        pal,
    );

    let filtered = state.filtered_provider_indices();
    let count = filtered.len();
    let rows: Vec<ListItem<'static>> = filtered
        .iter()
        .enumerate()
        .map(|(vis_i, &idx)| {
            let p = &state.providers[idx];
            let active_mark = if p.active { "*" } else { " " };
            let status_tag = match p.status.as_str() {
                "saved" => format!("[key:{}]", p.masked_key),
                "env" => "[env]".to_owned(),
                "local" => "[local]".to_owned(),
                "local-opt" => "[local-opt]".to_owned(),
                _ => "[unset]".to_owned(),
            };
            let line = format!(
                "{active_mark} {:<16} {:<24} {:<10} {:<16} {}",
                p.id,
                truncate(&p.name, 23),
                p.category,
                status_tag,
                truncate(&p.default_model, 24)
            );
            let style = if vis_i == state.modal_selected {
                Style::new()
                    .fg(pal.accent_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD)
            } else if p.active {
                Style::new().fg(pal.ok).add_modifier(Modifier::BOLD)
            } else if p.status == "saved" || p.status == "env" || p.status == "local" {
                Style::new().fg(pal.brand)
            } else {
                Style::new().fg(pal.muted)
            };
            ListItem::new(line).style(style)
        })
        .collect();
    render_scrolled_list(frame, parts[1], rows, state.modal_selected, count, hb);
    draw_button_row(
        frame,
        parts[2],
        pal,
        hb,
        &[
            ("Connect / Edit", ModalButton::Primary, pal.ok),
            ("+ Custom (c)", ModalButton::Secondary, pal.accent),
            ("Refresh /models", ModalButton::Refresh, pal.accent),
            ("Close", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn draw_custom_provider_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 78, 20);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Add Custom Provider Endpoint (OpenAI / Responses / Anthropic / Gemini) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(inner);

    let key_masked = if state.custom_form.api_key.is_empty() {
        "(optional — leave empty if local)".to_owned()
    } else {
        mask_key(&state.custom_form.api_key)
    };
    let wire_display = format!(
        "{}   (Space/Click to cycle: {})",
        state.custom_form.wire_str(),
        CustomProviderForm::WIRES.join(" | ")
    );
    let fields: [(&str, String); 5] = [
        (
            " 1. Slug (e.g. my-vllm, llama-local) ",
            state.custom_form.id.clone(),
        ),
        (" 2. Wire Protocol ", wire_display),
        (
            " 3. Base URL (e.g. http://127.0.0.1:8000/v1) ",
            state.custom_form.base_url.clone(),
        ),
        (" 4. API Key (optional) ", key_masked),
        (
            " 5. Default Model ",
            state.custom_form.default_model.clone(),
        ),
    ];
    for (idx, (label, val)) in fields.iter().enumerate() {
        hb.modal_fields.push((parts[idx], idx));
        let active = state.custom_form.field == idx;
        let b = Block::default()
            .title(*label)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(if active {
                Style::new().fg(pal.accent)
            } else {
                Style::new().fg(pal.border)
            });
        let text = if active && idx != 1 {
            format!("{val}_")
        } else {
            val.clone()
        };
        frame.render_widget(Paragraph::new(text).block(b), parts[idx]);
    }
    draw_button_row(
        frame,
        parts[5],
        pal,
        hb,
        &[
            ("Save & Activate", ModalButton::Primary, pal.ok),
            ("Back", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn draw_provider_connect_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 76, 16);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let title = format!(
        " Connect {} ({}) ",
        state.connect_form.provider_name, state.connect_form.provider_id
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(inner);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!(" {}", state.connect_form.note),
                Style::new().fg(pal.muted),
            )),
            Line::from(Span::styled(
                " Tab/Up/Down or Click field to edit · Enter saves with chmod 0600",
                Style::new().fg(pal.muted),
            )),
        ]),
        parts[0],
    );

    let key_display = if state.connect_form.api_key.is_empty() {
        if state.connect_form.key_optional {
            "(optional for local server)".to_owned()
        } else {
            "(paste API key or leave blank to reuse existing env/saved key)".to_owned()
        }
    } else {
        let m = mask_key(&state.connect_form.api_key);
        format!(
            "{m}  ({} chars)",
            state.connect_form.api_key.chars().count()
        )
    };
    let fields = [
        (" API Key ", key_display, 0usize),
        (" Base URL ", state.connect_form.base_url.clone(), 1usize),
        (
            " Default Model ",
            state.connect_form.default_model.clone(),
            2usize,
        ),
    ];
    for (label, value, idx) in fields {
        let area_f = parts[1 + idx];
        hb.modal_fields.push((area_f, idx));
        let active = state.connect_form.field == idx;
        let b = Block::default()
            .title(label)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(if active {
                Style::new().fg(pal.accent)
            } else {
                Style::new().fg(pal.border)
            });
        let text_style = if active {
            Style::new().fg(pal.brand).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(pal.muted)
        };
        frame.render_widget(
            Paragraph::new(if active { format!("{value}_") } else { value })
                .style(text_style)
                .block(b),
            area_f,
        );
    }

    draw_button_row(
        frame,
        parts[4],
        pal,
        hb,
        &[
            ("Save & Activate", ModalButton::Primary, pal.ok),
            ("Remove Key", ModalButton::Danger, pal.err),
            ("Back", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn draw_models_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 78, 22);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Model Picker (Enter/Click: switch, r: live GET /models, Esc: close) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(inner);
    draw_filter_bar(
        frame,
        &state.modal_query,
        "filter or type any custom model ID and press Enter...",
        parts[0],
        pal,
    );

    let filtered = state.filtered_models();
    let count = filtered.len();
    let rows: Vec<ListItem<'static>> = filtered
        .iter()
        .enumerate()
        .map(|(i, (model_id, prov_id))| {
            let is_cur = model_id == &state.model && prov_id == &state.provider_slug;
            let mark = if is_cur { "*" } else { " " };
            let line = format!("{mark} {:<44} [{}]", truncate(model_id, 43), prov_id);
            let style = if i == state.modal_selected {
                Style::new()
                    .fg(pal.accent_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD)
            } else if is_cur {
                Style::new().fg(pal.ok).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(pal.brand)
            };
            ListItem::new(line).style(style)
        })
        .collect();
    render_scrolled_list(frame, parts[1], rows, state.modal_selected, count, hb);
    draw_button_row(
        frame,
        parts[2],
        pal,
        hb,
        &[
            ("Select", ModalButton::Primary, pal.ok),
            ("Fetch /models", ModalButton::Refresh, pal.accent),
            ("Close", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn draw_hub_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    tab: HubTab,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 88, 24);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Hermes Hub — Plugins, Skills, Memory, MCP & Cron (Tab/1-5/Click) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(inner);

    // Tab strip
    let mut tab_spans: Vec<Span<'static>> = vec![Span::raw(" ")];
    let mut x = parts[0].x.saturating_add(1);
    for t in HubTab::all() {
        let chip = format!("[ {} ]", t.label());
        let w = chip.chars().count() as u16;
        hb.modal_tabs.push((Rect::new(x, parts[0].y, w, 1), t));
        let style = if t == tab {
            Style::new()
                .fg(pal.accent_fg)
                .bg(pal.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(pal.muted).bg(pal.chip_bg)
        };
        tab_spans.push(Span::styled(chip, style));
        tab_spans.push(Span::raw(" "));
        x = x.saturating_add(w + 1);
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), parts[0]);

    if state.hub_draft_kind != HubDraftKind::None {
        let placeholder = match state.hub_draft_kind {
            HubDraftKind::Plugin => "new plugin: name|description (Enter saves)",
            HubDraftKind::Skill => "new skill: name|description (Enter saves)",
            HubDraftKind::Mcp => "add MCP: name|command_or_url (Enter saves)",
            HubDraftKind::Cron => "add cron: label|0 * * * *|prompt (Enter saves)",
            HubDraftKind::Memory | HubDraftKind::None => "new fact...",
        };
        draw_filter_bar(frame, &state.hub_draft_input, placeholder, parts[1], pal);
    } else if tab == HubTab::Memory && state.memory_draft_mode {
        draw_filter_bar(
            frame,
            &state.memory_draft_text,
            "type new memory fact and press Enter to save...",
            parts[1],
            pal,
        );
    } else {
        draw_filter_bar(
            frame,
            &state.modal_query,
            "filter entries...",
            parts[1],
            pal,
        );
    }

    let q = state.modal_query.trim().to_ascii_lowercase();
    let rows: Vec<ListItem<'static>> = match tab {
        HubTab::Plugins => {
            let items: Vec<&TuiPluginItem> = state
                .plugins
                .iter()
                .filter(|p| {
                    q.is_empty()
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.description.to_ascii_lowercase().contains(&q)
                })
                .collect();
            items
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let badge = if p.enabled && (p.installed || p.bundled) {
                        "[ON ]"
                    } else if p.installed || p.bundled {
                        "[OFF]"
                    } else {
                        "[GET]"
                    };
                    let origin = if p.bundled {
                        "built-in"
                    } else if p.installed {
                        "installed"
                    } else {
                        "catalog"
                    };
                    let line = format!(
                        " {badge} {:<18} {:<10} {}",
                        truncate(&p.name, 17),
                        origin,
                        truncate(&p.description, 46)
                    );
                    row_item(line, i == state.modal_selected, p.enabled, pal)
                })
                .collect()
        }
        HubTab::Skills => {
            let items: Vec<&TuiSkillItem> = state
                .skills
                .iter()
                .filter(|s| {
                    q.is_empty()
                        || s.name.to_ascii_lowercase().contains(&q)
                        || s.description.to_ascii_lowercase().contains(&q)
                })
                .collect();
            items
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let badge = if !s.installed {
                        "[GET]"
                    } else if s.status == "active" {
                        "[ACT]"
                    } else {
                        "[CND]"
                    };
                    let line = format!(
                        " {badge} {:<20} {:<10} {}",
                        truncate(&s.name, 19),
                        s.status,
                        truncate(&s.description, 44)
                    );
                    row_item(line, i == state.modal_selected, s.installed, pal)
                })
                .collect()
        }
        HubTab::Memory => {
            let items: Vec<&TuiMemoryItem> = state
                .memories
                .iter()
                .filter(|m| {
                    q.is_empty()
                        || m.content.to_ascii_lowercase().contains(&q)
                        || m.kind.to_ascii_lowercase().contains(&q)
                })
                .collect();
            items
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let line = format!(
                        " [{:<10}] {}",
                        truncate(&m.kind, 10),
                        truncate(&m.content, 64)
                    );
                    row_item(line, i == state.modal_selected, true, pal)
                })
                .collect()
        }
        HubTab::Mcp => {
            let items: Vec<&TuiMcpItem> = state
                .mcp_servers
                .iter()
                .filter(|m| q.is_empty() || m.name.to_ascii_lowercase().contains(&q))
                .collect();
            items
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let line = format!(
                        " {:<20} {:<18} exposure={}",
                        truncate(&m.name, 19),
                        truncate(&m.transport, 17),
                        m.exposure
                    );
                    row_item(line, i == state.modal_selected, true, pal)
                })
                .collect()
        }
        HubTab::Cron => {
            let items: Vec<&TuiScheduleItem> = state
                .schedules
                .iter()
                .filter(|s| {
                    q.is_empty()
                        || s.label.to_ascii_lowercase().contains(&q)
                        || s.cron.to_ascii_lowercase().contains(&q)
                })
                .collect();
            items
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let line = format!(
                        " {:<20} {:<16} {:<16} {}",
                        truncate(&s.label, 19),
                        truncate(&s.cron, 15),
                        truncate(&s.timezone, 15),
                        s.status
                    );
                    row_item(line, i == state.modal_selected, true, pal)
                })
                .collect()
        }
    };
    let count = rows.len();
    render_scrolled_list(frame, parts[2], rows, state.modal_selected, count, hb);

    match tab {
        HubTab::Plugins => draw_button_row(
            frame,
            parts[3],
            pal,
            hb,
            &[
                ("Install / Toggle", ModalButton::Primary, pal.ok),
                ("+ New (a)", ModalButton::Secondary, pal.accent),
                ("Remove (x)", ModalButton::Danger, pal.err),
                ("Refresh", ModalButton::Refresh, pal.accent),
                ("Close", ModalButton::Close, pal.muted),
            ],
            &state.modal_status,
        ),
        HubTab::Skills => draw_button_row(
            frame,
            parts[3],
            pal,
            hb,
            &[
                ("Install Template", ModalButton::Primary, pal.ok),
                ("+ New (a)", ModalButton::Secondary, pal.accent),
                ("Remove (x)", ModalButton::Danger, pal.err),
                ("Refresh", ModalButton::Refresh, pal.accent),
                ("Close", ModalButton::Close, pal.muted),
            ],
            &state.modal_status,
        ),
        HubTab::Memory => draw_button_row(
            frame,
            parts[3],
            pal,
            hb,
            &[
                ("Insert to Chat", ModalButton::Primary, pal.ok),
                ("Add Fact (a)", ModalButton::Secondary, pal.accent),
                ("Refresh", ModalButton::Refresh, pal.accent),
                ("Close", ModalButton::Close, pal.muted),
            ],
            &state.modal_status,
        ),
        HubTab::Mcp | HubTab::Cron => draw_button_row(
            frame,
            parts[3],
            pal,
            hb,
            &[
                ("+ Add (a)", ModalButton::Secondary, pal.ok),
                ("Refresh", ModalButton::Refresh, pal.accent),
                ("Close", ModalButton::Close, pal.muted),
            ],
            &state.modal_status,
        ),
    }
}

fn draw_files_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 96, 26);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Workspace Files & Git Status (Enter/Click: preview or insert @file) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(inner);
    draw_filter_bar(
        frame,
        &state.modal_query,
        "filter workspace files...",
        parts[0],
        pal,
    );

    let cols = Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(parts[1]);
    let files = state.filtered_files();
    let count = files.len();
    let rows: Vec<ListItem<'static>> = files
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let active = p == &state.file_preview_path;
            row_item(format!(" {p}"), i == state.modal_selected, active, pal)
        })
        .collect();
    render_scrolled_list(frame, cols[0], rows, state.modal_selected, count, hb);

    let preview_title = if state.file_preview_path.is_empty() {
        " Git Status & Preview ".to_owned()
    } else {
        format!(" {} ", state.file_preview_path)
    };
    let preview_block = Block::default()
        .title(preview_title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.border));
    let body = if !state.file_preview_content.is_empty() {
        state.file_preview_content.clone()
    } else if !state.file_git_status.is_empty() {
        format!("Git status:\n{}", state.file_git_status)
    } else {
        "Select a file on the left (Enter/Click) to inspect or insert @file, or run /diff for colored git diff.".to_owned()
    };
    let preview_lines: Vec<Line<'static>> = if state.file_preview_path == "git diff" {
        body.lines()
            .map(|l| Line::from(super::syntax::highlight_diff_line(l, pal)))
            .collect()
    } else {
        let ext = state.file_preview_path.rsplit('.').next().unwrap_or("");
        let lang = super::syntax::SyntaxLang::from_fence(ext);
        body.lines()
            .map(|l| Line::from(super::syntax::highlight_line(l, lang, pal)))
            .collect()
    };
    frame.render_widget(
        Paragraph::new(preview_lines)
            .block(preview_block)
            .style(Style::new().bg(pal.code_bg))
            .wrap(Wrap { trim: false }),
        cols[1],
    );

    draw_button_row(
        frame,
        parts[2],
        pal,
        hb,
        &[
            ("Preview / Insert", ModalButton::Primary, pal.ok),
            ("Insert @file", ModalButton::Secondary, pal.accent),
            ("Refresh", ModalButton::Refresh, pal.accent),
            ("Close", ModalButton::Close, pal.muted),
        ],
        &state.modal_status,
    );
}

fn row_item(line: String, selected: bool, active: bool, pal: ThemePalette) -> ListItem<'static> {
    let style = if selected {
        Style::new()
            .fg(pal.accent_fg)
            .bg(pal.accent)
            .add_modifier(Modifier::BOLD)
    } else if active {
        Style::new().fg(pal.brand)
    } else {
        Style::new().fg(pal.muted)
    };
    ListItem::new(line).style(style)
}

fn draw_tools_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 64, 22);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(format!(
            " Active Tools ({}) — profile [{}] ",
            state.tool_names.len(),
            state.profile
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(inner);
    draw_filter_bar(
        frame,
        &state.modal_query,
        "filter tool names...",
        parts[0],
        pal,
    );
    let filtered = state.filtered_tools();
    let count = filtered.len();
    let rows: Vec<ListItem<'static>> = filtered
        .iter()
        .enumerate()
        .map(|(i, t)| row_item(format!(" - {t}"), i == state.modal_selected, true, pal))
        .collect();
    render_scrolled_list(frame, parts[1], rows, state.modal_selected, count, hb);
    draw_button_row(
        frame,
        parts[2],
        pal,
        hb,
        &[("Close", ModalButton::Close, pal.muted)],
        "",
    );
}

fn draw_theme_modal(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let modal = centered_rect(area, 58, 12);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Color Theme (Up/Down live preview, Enter/Click: save) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([Constraint::Min(4), Constraint::Length(1)]).split(inner);
    let rows: Vec<ListItem<'static>> = THEME_ITEMS
        .iter()
        .enumerate()
        .map(|(i, (slug, label))| {
            let mark = if *slug == state.theme_slug { "*" } else { " " };
            row_item(
                format!(" {mark} {label}"),
                i == state.modal_selected,
                true,
                pal,
            )
        })
        .collect();
    render_scrolled_list(
        frame,
        parts[0],
        rows,
        state.modal_selected,
        THEME_ITEMS.len(),
        hb,
    );
    draw_button_row(
        frame,
        parts[1],
        pal,
        hb,
        &[
            ("Apply", ModalButton::Primary, pal.ok),
            ("Close", ModalButton::Close, pal.muted),
        ],
        "",
    );
}

fn draw_help_modal(frame: &mut Frame<'_>, area: Rect, pal: ThemePalette, hb: &mut LayoutHitboxes) {
    let modal = centered_rect(area, 74, 21);
    hb.modal_rect = Some(modal);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" PrimeCortex Shortcuts, Mouse & Slash Commands ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent))
        .style(Style::new().bg(pal.panel_bg).fg(pal.brand));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let parts = Layout::vertical([Constraint::Min(6), Constraint::Length(1)]).split(inner);
    let rows = vec![
        Line::from(Span::styled(
            " Global Shortcuts",
            Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
        )),
        Line::from("  Ctrl-K          Command Palette (search all actions)"),
        Line::from("  Ctrl-P          Providers & API Keys (28 OpenCode providers)"),
        Line::from("  Ctrl-M          Model Picker + live GET /models refresh"),
        Line::from("  Ctrl-G          Hermes Hub (Plugins, Skills, Memory, MCP, Cron)"),
        Line::from("  Ctrl-N / Ctrl-B New session / Toggle sidebars (Zen mode)"),
        Line::from("  Ctrl-T / Tab    Toggle thinking / Cycle focus"),
        Line::from("  Ctrl-C / Ctrl-Q Quit (cancels running turn safely)"),
        Line::from(""),
        Line::from(Span::styled(
            " Mouse (Linux, SSH & Windows Terminal)",
            Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
        )),
        Line::from(
            "  Left Click      Top menu chips, sessions, modal rows, buttons, [Allow]/[Deny]",
        ),
        Line::from("  Mouse Wheel     Scrolls transcript, session list, or open modal"),
        Line::from(""),
        Line::from(Span::styled(
            " Slash Commands",
            Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
        )),
        Line::from("  /connect [id]  /models  /hub  /plugins  /skills  /memory  /mcp"),
        Line::from("  /theme  /tools  /new  /fork  /delete  /model  /reasoning  /clear"),
    ];
    frame.render_widget(Paragraph::new(rows).wrap(Wrap { trim: false }), parts[0]);
    draw_button_row(
        frame,
        parts[1],
        pal,
        hb,
        &[("Close", ModalButton::Close, pal.muted)],
        "",
    );
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('~');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::{ModalKind, TuiState};
    use crate::tui::theme::{HubTab, LayoutHitboxes, ThemePalette};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render_modal_text(state: &TuiState) -> (String, LayoutHitboxes) {
        let backend = TestBackend::new(110, 32);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut hb = LayoutHitboxes::default();
        let pal = ThemePalette::by_slug(&state.theme_slug);
        terminal
            .draw(|f| {
                let area = f.area();
                if let Some(kind) = state.active_modal {
                    draw_modal(f, state, kind, area, pal, &mut hb);
                }
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        (out, hb)
    }

    #[test]
    fn renders_providers_and_custom_provider_modals() {
        let mut s = TuiState::new();
        s.active_modal = Some(ModalKind::Providers);
        let (text, hb) = render_modal_text(&s);
        assert!(text.contains("Providers"));
        assert!(hb.modal_rect.is_some());
        assert!(!hb.modal_rows.is_empty());

        s.active_modal = Some(ModalKind::CustomProvider);
        let (ctext, chb) = render_modal_text(&s);
        assert!(ctext.contains("Custom Provider"));
        assert!(chb.modal_rect.is_some());
    }

    #[test]
    fn renders_files_modal_with_colored_git_diff() {
        let mut s = TuiState::new();
        s.active_modal = Some(ModalKind::Files);
        s.workspace_files = vec!["src/main.rs".to_owned(), "Cargo.toml".to_owned()];
        s.file_preview_path = "git diff".to_owned();
        s.file_preview_content =
            "diff --git a/src/main.rs b/src/main.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n".to_owned();
        let (text, hb) = render_modal_text(&s);
        assert!(text.contains("git diff"));
        assert!(text.contains("+new"));
        assert!(hb.modal_rect.is_some());
    }

    #[test]
    fn renders_all_hub_tabs_and_help_theme_models_modals() {
        let mut s = TuiState::new();
        for tab in HubTab::all() {
            s.hub_tab = tab;
            s.active_modal = Some(ModalKind::Hub(tab));
            let (text, hb) = render_modal_text(&s);
            assert!(
                hb.modal_rect.is_some(),
                "hub tab {tab:?} must set modal_rect"
            );
            assert!(
                text.contains("Hub"),
                "hub tab {tab:?} must render Hub title"
            );
        }
        for kind in [
            ModalKind::Models,
            ModalKind::Theme,
            ModalKind::Tools,
            ModalKind::Help,
        ] {
            s.active_modal = Some(kind);
            let (_, hb) = render_modal_text(&s);
            assert!(
                hb.modal_rect.is_some(),
                "modal {kind:?} must set modal_rect"
            );
        }
    }
}
