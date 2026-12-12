//! OpenCode-style ratatui rendering of [`crate::tui::state::TuiState`]:
//! clickable top menu bar, responsive 3-column workspace (Sessions | Chat |
//! Context Inspector, toggleable via `Ctrl-B`), clickable inline approvals,
//! 5 themes, and full overlay modals via [`super::modals_render`].

use super::markdown::parse_lines;
use super::modals_render::draw_modal;
use super::state::{Focus, TranscriptLine, TuiState};
use super::theme::{LayoutHitboxes, ThemePalette, TopMenuAction};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Wrap};

/// Width of the session-list column.
pub const SESSION_LIST_WIDTH: u16 = 28;
/// Width of the right-hand Context Inspector column (when terminal >= 108 cols).
pub const CONTEXT_SIDEBAR_WIDTH: u16 = 30;
/// Minimum terminal width to show the right-hand Context Inspector.
pub const CONTEXT_SIDEBAR_MIN_COLS: u16 = 108;
/// Height of the header/menu row.
pub const HEADER_HEIGHT: u16 = 1;
/// Height of the status row.
pub const STATUS_HEIGHT: u16 = 1;
/// Hard cap for the auto-sized composer (content rows).
pub const MAX_COMPOSER_ROWS: u16 = 6;

/// Composer content height (auto-resize): newlines + 1, capped.
#[must_use]
pub fn composer_height(state: &TuiState) -> u16 {
    let rows = state.composer.matches('\n').count() as u16 + 1;
    rows.clamp(1, MAX_COMPOSER_ROWS)
}

/// Draw the whole TUI without returning hitboxes (used by unit tests).
pub fn draw(frame: &mut Frame<'_>, state: &TuiState) {
    let mut hb = LayoutHitboxes::default();
    draw_with_hitboxes(frame, state, &mut hb);
}

/// Draw the whole TUI for one frame and record exact screen hitboxes for mouse clicks/scroll.
pub fn draw_with_hitboxes(frame: &mut Frame<'_>, state: &TuiState, hb: &mut LayoutHitboxes) {
    hb.clear();
    let pal = ThemePalette::by_slug(&state.theme_slug);
    let area = frame.area();
    let approval_extra = if state.pending_approval.is_some() || state.pending_delete.is_some() {
        1
    } else {
        0
    };
    let composer_h = composer_height(state) + 2 + approval_extra;
    let constraints = [
        Constraint::Length(HEADER_HEIGHT),
        Constraint::Min(3),
        Constraint::Length(composer_h),
        Constraint::Length(STATUS_HEIGHT),
    ];
    let rows = Layout::vertical(constraints).split(area);

    draw_header(frame, state, rows[0], pal, hb);

    let show_sessions = state.show_sidebars && area.width >= 68;
    let show_context = state.show_sidebars && area.width >= CONTEXT_SIDEBAR_MIN_COLS;
    if show_sessions && show_context {
        let cols = Layout::horizontal([
            Constraint::Length(SESSION_LIST_WIDTH),
            Constraint::Min(20),
            Constraint::Length(CONTEXT_SIDEBAR_WIDTH),
        ])
        .split(rows[1]);
        draw_sessions(frame, state, cols[0], pal, hb);
        draw_transcript(frame, state, cols[1], pal, hb);
        draw_context_sidebar(frame, state, cols[2], pal, hb);
    } else if show_sessions {
        let cols =
            Layout::horizontal([Constraint::Length(SESSION_LIST_WIDTH), Constraint::Min(10)])
                .split(rows[1]);
        draw_sessions(frame, state, cols[0], pal, hb);
        draw_transcript(frame, state, cols[1], pal, hb);
    } else {
        draw_transcript(frame, state, rows[1], pal, hb);
    }

    draw_composer(frame, state, rows[2], pal, hb);
    draw_status(frame, state, rows[3], pal);

    let active_modal = state.active_modal.or_else(|| {
        state
            .palette_open
            .then_some(super::state::ModalKind::Palette)
    });
    if active_modal.is_none() {
        let ac = state.autocomplete_items();
        if !ac.is_empty() {
            draw_autocomplete_popup(frame, state, &ac, rows[2], pal, hb);
        }
    }
    if let Some(modal) = active_modal {
        draw_modal(frame, state, modal, area, pal, hb);
    }

    if state.focus == Focus::Composer
        && state.pending_approval.is_none()
        && state.pending_delete.is_none()
        && active_modal.is_none()
    {
        let before: String = state.composer.chars().take(state.cursor).collect();
        let line_offset = before.matches('\n').count() as u16;
        let col_in_line = before
            .rsplit('\n')
            .next()
            .map_or(0, |s: &str| s.chars().count()) as u16;
        let prompt_len = 2u16;
        let x = rows[2].x.saturating_add(1 + prompt_len + col_in_line);
        let max_x = rows[2].x.saturating_add(rows[2].width.saturating_sub(1));
        let y = rows[2].y.saturating_add(1 + line_offset);
        let max_y = rows[2].y.saturating_add(rows[2].height.saturating_sub(1));
        frame.set_cursor_position((x.min(max_x), y.min(max_y)));
    }
}

fn draw_header(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let mut parts: Vec<Span<'static>> = Vec::new();
    let brand_text = " PrimeCortex ";
    let mut x = area.x;
    let brand_w = brand_text.chars().count() as u16;
    hb.top_buttons
        .push((Rect::new(x, area.y, brand_w, 1), TopMenuAction::Palette));
    parts.push(Span::styled(
        brand_text,
        Style::new()
            .fg(pal.accent_fg)
            .bg(pal.accent)
            .add_modifier(Modifier::BOLD),
    ));
    x = x.saturating_add(brand_w);

    let menu_items: &[(&str, TopMenuAction)] = &[
        ("New", TopMenuAction::NewSession),
        ("Providers", TopMenuAction::Providers),
        ("Models", TopMenuAction::Models),
        ("Hub", TopMenuAction::Hub),
        ("Files", TopMenuAction::Files),
        ("Tools", TopMenuAction::Tools),
        ("Theme", TopMenuAction::Theme),
        ("Help", TopMenuAction::Help),
    ];
    for (label, action) in menu_items {
        if x.saturating_add(label.len() as u16 + 4) > area.x + area.width.saturating_sub(26) {
            break;
        }
        parts.push(Span::raw(" "));
        x = x.saturating_add(1);
        let chip = format!("[{label}]");
        let w = chip.chars().count() as u16;
        hb.top_buttons.push((Rect::new(x, area.y, w, 1), *action));
        parts.push(Span::styled(
            chip,
            Style::new().fg(pal.brand).bg(pal.chip_bg),
        ));
        x = x.saturating_add(w);
    }

    let model = if state.model.is_empty() {
        state
            .selected_session()
            .map_or_else(|| "-".to_owned(), |s| s.model.clone())
    } else {
        state.model.clone()
    };
    let status = if state.pending_approval.is_some() {
        Span::styled(
            "approval?",
            Style::new().fg(pal.warn).add_modifier(Modifier::BOLD),
        )
    } else if state.running {
        Span::styled(
            "streaming",
            Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("ready", Style::new().fg(pal.ok))
    };

    parts.push(Span::styled("  ", Style::new().fg(pal.border)));
    parts.push(Span::styled(
        truncate(&model, 24),
        Style::new().fg(pal.brand).add_modifier(Modifier::BOLD),
    ));
    parts.push(Span::styled(
        format!(" [{}]", state.profile),
        Style::new().fg(pal.muted),
    ));
    parts.push(Span::styled(" | ", Style::new().fg(pal.border)));
    parts.push(status);

    frame.render_widget(
        Paragraph::new(Line::from(parts)).style(Style::new().bg(pal.surface)),
        area,
    );
}

fn draw_sessions(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    hb.sessions_pane = Some(area);
    let focused = state.focus == Focus::SessionList;
    let title = if focused {
        " Sessions (focused) "
    } else {
        " Sessions "
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::new().fg(pal.accent)
        } else {
            Style::new().fg(pal.border)
        });
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height < 2 {
        return;
    }
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);

    let new_chip = "[+ New]";
    let del_chip = "[Del]";
    let new_w = new_chip.chars().count() as u16;
    let del_w = del_chip.chars().count() as u16;
    hb.session_new_btn = Some(Rect::new(parts[0].x + 1, parts[0].y, new_w, 1));
    hb.session_del_btn = Some(Rect::new(parts[0].x + 2 + new_w, parts[0].y, del_w, 1));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                new_chip,
                Style::new()
                    .fg(pal.ok)
                    .bg(pal.chip_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(del_chip, Style::new().fg(pal.err).bg(pal.chip_bg)),
        ])),
        parts[0],
    );

    let list_area = parts[1];
    let viewport = usize::from(list_area.height).max(1);
    let max_offset = state.sessions.len().saturating_sub(viewport);
    let offset = state.session_scroll.min(max_offset);

    let items: Vec<ListItem<'_>> = if state.sessions.is_empty() {
        vec![ListItem::new(Span::styled(
            "  No sessions yet",
            Style::new().fg(pal.muted),
        ))]
    } else {
        state
            .sessions
            .iter()
            .enumerate()
            .skip(offset)
            .take(viewport)
            .enumerate()
            .map(|(vis_row, (i, session))| {
                hb.session_items.push((
                    Rect::new(
                        list_area.x,
                        list_area.y.saturating_add(vis_row as u16),
                        list_area.width,
                        1,
                    ),
                    i,
                ));
                let marker = if Some(session.id) == state.active_session {
                    "*"
                } else if i == state.selected {
                    ">"
                } else {
                    " "
                };
                let label = session
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "(untitled)".to_owned());
                let max_w = list_area.width.saturating_sub(3) as usize;
                let short = truncate(&label, max_w.max(8));
                let mut style = Style::new();
                if Some(session.id) == state.active_session {
                    style = style.fg(pal.accent).add_modifier(Modifier::BOLD);
                }
                if i == state.selected && focused {
                    style = style.fg(pal.accent_fg).bg(pal.accent);
                } else if i == state.selected {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                ListItem::new(format!("{marker} {short}")).style(style)
            })
            .collect()
    };
    frame.render_widget(List::new(items), list_area);
}

fn draw_context_sidebar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    hb.context_pane = Some(area);
    let block = Block::default()
        .title(" Context ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.border));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let model = if state.model.is_empty() {
        "-"
    } else {
        state.model.as_str()
    };
    lines.push(Line::from(vec![
        Span::styled("Provider ", Style::new().fg(pal.muted)),
        Span::styled(
            truncate(&state.provider_slug, 17),
            Style::new().fg(pal.accent),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Key      ", Style::new().fg(pal.muted)),
        Span::styled(
            truncate(&state.provider_key_status, 17),
            if state.provider_key_status == "offline" || state.provider_key_status == "unset" {
                Style::new().fg(pal.warn)
            } else {
                Style::new().fg(pal.ok)
            },
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Model    ", Style::new().fg(pal.muted)),
        Span::styled(truncate(model, 17), Style::new().fg(pal.brand)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Profile  ", Style::new().fg(pal.muted)),
        Span::styled(state.profile.clone(), Style::new().fg(pal.ok)),
    ]));
    if !state.cwd.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("CWD      ", Style::new().fg(pal.muted)),
            Span::raw(shorten_path(&state.cwd, 17)),
        ]));
    }
    let enabled_plugins = state
        .plugins
        .iter()
        .filter(|p| p.enabled && (p.installed || p.bundled))
        .count();
    let installed_skills = state.skills.iter().filter(|s| s.installed).count();
    lines.push(Line::from(vec![
        Span::styled("Hub      ", Style::new().fg(pal.muted)),
        Span::styled(
            format!("{enabled_plugins} plugins / {installed_skills} skills"),
            Style::new().fg(pal.brand),
        ),
    ]));

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("Tools ({})", state.tool_names.len()),
        Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
    )));
    let priority = [
        "fs.read",
        "fs.edit",
        "fs.write",
        "shell.run",
        "memory.recall",
        "tool_search",
        "lsp.diagnostics",
        "todo.list",
    ];
    let mut shown: Vec<&str> = priority
        .iter()
        .copied()
        .filter(|p| state.tool_names.iter().any(|n| n == p))
        .collect();
    for name in &state.tool_names {
        if shown.len() >= 6 {
            break;
        }
        if !shown.contains(&name.as_str()) {
            shown.push(name.as_str());
        }
    }
    for name in shown {
        lines.push(Line::from(Span::styled(
            format!(" - {name}"),
            Style::new().fg(pal.muted),
        )));
    }
    if state.tool_names.len() > 6 {
        lines.push(Line::from(Span::styled(
            format!(" +{} more (/tools)", state.tool_names.len() - 6),
            Style::new().fg(pal.muted),
        )));
    }
    if !state.last_usage.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Last Turn",
            Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            truncate(&state.last_usage, 26),
            Style::new().fg(pal.muted),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Quick Actions (Click)",
        Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
    )));
    let quick_actions: &[(&str, &str, TopMenuAction)] = &[
        ("^P", "Providers & Keys", TopMenuAction::Providers),
        ("^M", "Switch Model", TopMenuAction::Models),
        ("^G", "Hermes Hub", TopMenuAction::Hub),
        ("^K", "Command Palette", TopMenuAction::Palette),
        ("^B", "Toggle Sidebars", TopMenuAction::ToggleSidebars),
    ];
    for (k, d, act) in quick_actions {
        let row_y = inner.y.saturating_add(lines.len() as u16);
        if row_y < inner.y + inner.height {
            hb.context_actions
                .push((Rect::new(inner.x, row_y, inner.width, 1), *act));
        }
        lines.push(Line::from(vec![
            Span::styled(format!(" {k:<4}"), Style::new().fg(pal.warn)),
            Span::styled(*d, Style::new().fg(pal.brand)),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn md_spans(text: &str, base_style: Style, pal: ThemePalette) -> Vec<Line<'static>> {
    parse_lines(text)
        .into_iter()
        .map(|spans| {
            Line::from(
                spans
                    .into_iter()
                    .map(|s| {
                        let mut style = base_style;
                        if s.style.is_bold() {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        if s.style.is_italic() {
                            style = style.add_modifier(Modifier::ITALIC);
                        }
                        if s.style.is_code() {
                            style = style.fg(pal.ok);
                        }
                        Span::styled(s.text, style)
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn transcript_lines(
    state: &TuiState,
    pal: ThemePalette,
) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut tool_line_map: Vec<Option<usize>> = Vec::new();
    let mut push_line = |line: Line<'static>, tool_idx: Option<usize>| {
        lines.push(line);
        tool_line_map.push(tool_idx);
    };
    if state.lines.is_empty() {
        push_line(Line::from(""), None);
        push_line(
            Line::from(vec![
                Span::raw("   "),
                Span::styled(
                    "PrimeCortex",
                    Style::new().fg(pal.brand).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    if state.model.is_empty() {
                        "terminal agent".to_owned()
                    } else {
                        format!("{} ({})", state.model, state.provider_slug)
                    },
                    Style::new().fg(pal.accent),
                ),
            ]),
            None,
        );
        push_line(
            Line::from(Span::styled(
                "   ─────────────────────────────────────────────────────",
                Style::new().fg(pal.border),
            )),
            None,
        );
        for (k1, d1, k2, d2) in [
            ("Ctrl-P", "Providers & Keys", "Ctrl-M", "Switch Model"),
            ("Ctrl-G", "Hermes Hub      ", "Ctrl-E", "Files & Git"),
            ("Ctrl-K", "Command Palette ", "Ctrl-O", "Tool Outputs"),
            ("Ctrl-T", "Thinking        ", "Ctrl-B", "Zen Mode"),
            ("/new  ", "New session     ", "F1    ", "All Shortcuts"),
        ] {
            push_line(
                Line::from(vec![
                    Span::raw("   "),
                    Span::styled(k1, Style::new().fg(pal.warn).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("  {d1}  "), Style::new().fg(pal.muted)),
                    Span::styled(k2, Style::new().fg(pal.warn).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("  {d2}"), Style::new().fg(pal.muted)),
                ]),
                None,
            );
        }
        if state.provider_slug == "fake" {
            push_line(Line::from(""), None);
            push_line(
                Line::from(Span::styled(
                    "   Tip: press Ctrl-P or click [Providers] above to connect an API key or custom URL.",
                    Style::new().fg(pal.warn),
                )),
                None,
            );
        }
        return (lines, tool_line_map);
    }
    for (src_idx, line) in state.lines.iter().enumerate() {
        match line {
            TranscriptLine::User(text) => {
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "┃ you  " } else { "┃      " }.to_owned(),
                        Style::new().fg(pal.ok).add_modifier(Modifier::BOLD),
                    )];
                    for s in md {
                        let mut style = Style::new();
                        if s.style.is_bold() {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        if s.style.is_italic() {
                            style = style.add_modifier(Modifier::ITALIC);
                        }
                        if s.style.is_code() {
                            style = style.fg(pal.accent);
                        }
                        row.push(Span::styled(s.text, style));
                    }
                    push_line(Line::from(row), None);
                }
                push_line(Line::from(""), None);
            }
            TranscriptLine::Assistant(text) => {
                if text.is_empty() {
                    continue;
                }
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "┃ pc   " } else { "┃      " }.to_owned(),
                        Style::new().fg(pal.accent).add_modifier(Modifier::BOLD),
                    )];
                    for s in md {
                        let mut style = Style::new();
                        if s.style.is_bold() {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        if s.style.is_italic() {
                            style = style.add_modifier(Modifier::ITALIC);
                        }
                        if s.style.is_code() {
                            style = style.fg(pal.ok);
                        }
                        row.push(Span::styled(s.text, style));
                    }
                    push_line(Line::from(row), None);
                }
                push_line(Line::from(""), None);
            }
            TranscriptLine::Thinking(text) => {
                if state.show_thinking {
                    if text.is_empty() {
                        continue;
                    }
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "  think " } else { "        " };
                        push_line(
                            Line::from(vec![
                                Span::styled(prefix.to_owned(), pal.thinking()),
                                Span::styled(part.to_owned(), pal.thinking()),
                            ]),
                            None,
                        );
                    }
                } else if !text.trim().is_empty() {
                    push_line(
                        Line::from(Span::styled(
                            "  think hidden (Ctrl-T)".to_owned(),
                            pal.thinking(),
                        )),
                        None,
                    );
                }
            }
            TranscriptLine::Tool { name, status, args } => {
                let (marker, color) = tool_marker(status, pal);
                let out_entry = state.tool_outputs.get(&src_idx);
                let toggle_tag = match out_entry {
                    Some((_, true)) => " [-]",
                    Some((_, false)) => " [+]",
                    None => "",
                };
                push_line(
                    Line::from(vec![
                        Span::styled(
                            format!("  {marker} {name} "),
                            Style::new().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("[{status}]{toggle_tag}"), Style::new().fg(color)),
                        Span::styled(
                            format!(" {}", truncate(args, 68)),
                            Style::new().fg(pal.muted),
                        ),
                    ]),
                    Some(src_idx),
                );
                if let Some((out, true)) = out_entry {
                    for sub in out.lines().take(12) {
                        push_line(
                            Line::from(vec![
                                Span::styled("    | ", Style::new().fg(pal.border)),
                                Span::styled(truncate(sub, 120), Style::new().fg(pal.muted)),
                            ]),
                            Some(src_idx),
                        );
                    }
                }
            }
            TranscriptLine::System(text) => {
                for md in md_spans(text, Style::new().fg(pal.muted), pal) {
                    push_line(md, None);
                }
            }
        }
    }
    (lines, tool_line_map)
}

fn draw_transcript(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    hb.transcript_pane = Some(area);
    let focused = state.focus == Focus::Transcript;
    let title = if state.scroll > 0 {
        format!(" Chat (scroll -{}) ", state.scroll)
    } else {
        " Chat ".to_owned()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::new().fg(pal.accent)
        } else {
            Style::new().fg(pal.border)
        });
    let (lines, tool_map) = transcript_lines(state, pal);
    let total = lines.len();
    let viewport = usize::from(area.height.saturating_sub(2));
    let max_scroll = total.saturating_sub(viewport);
    let offset = max_scroll.saturating_sub(state.scroll);
    let inner_x = area.x.saturating_add(1);
    let inner_w = area.width.saturating_sub(2);
    for vis_row in 0..viewport {
        if let Some(Some(src_idx)) = tool_map.get(offset + vis_row) {
            hb.tool_rows.push((
                Rect::new(
                    inner_x,
                    area.y.saturating_add(1 + vis_row as u16),
                    inner_w,
                    1,
                ),
                *src_idx,
            ));
        }
    }
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn draw_autocomplete_popup(
    frame: &mut Frame<'_>,
    state: &TuiState,
    items: &[(String, String)],
    composer_area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    let h = (items.len() as u16 + 2)
        .min(composer_area.y.saturating_sub(1))
        .max(3);
    if composer_area.y < h {
        return;
    }
    let w = composer_area.width.min(76);
    let rect = Rect::new(composer_area.x, composer_area.y - h, w, h);
    frame.render_widget(ratatui::widgets::Clear, rect);
    let block = Block::default()
        .title(" Autocomplete (Tab/Click insert, Up/Down select) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal.accent));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let sel = state
        .autocomplete_selected
        .min(items.len().saturating_sub(1));
    let rows: Vec<ListItem<'static>> = items
        .iter()
        .enumerate()
        .take(usize::from(inner.height))
        .map(|(i, (cmd, desc))| {
            hb.autocomplete_rows.push((
                Rect::new(inner.x, inner.y.saturating_add(i as u16), inner.width, 1),
                i,
            ));
            let line = format!(" {:<24} {}", truncate(cmd, 23), truncate(desc, 44));
            let style = if i == sel {
                Style::new()
                    .fg(pal.accent_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(pal.brand)
            };
            ListItem::new(line).style(style)
        })
        .collect();
    frame.render_widget(List::new(rows), inner);
}

fn tool_marker(status: &str, pal: ThemePalette) -> (&'static str, ratatui::style::Color) {
    match status {
        "running" => ("*", pal.warn),
        "ok" => ("+", pal.ok),
        "error" => ("!", pal.err),
        "denied" => ("x", pal.err),
        _ => ("-", pal.muted),
    }
}

fn draw_composer(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    pal: ThemePalette,
    hb: &mut LayoutHitboxes,
) {
    hb.composer_pane = Some(area);
    let title = if state.pending_approval.is_some() {
        " Approval Required "
    } else if state.pending_delete.is_some() {
        " Confirm Delete "
    } else if state.running {
        " Composer (type + Enter to STEER live; empty Enter/Esc cancels) "
    } else if state.focus != Focus::Composer {
        " Composer (Tab/Esc/Click: focus) "
    } else {
        " Composer (/ commands, @ files & skills) "
    };
    let focused =
        state.focus == Focus::Composer && state.active_modal.is_none() && !state.palette_open;
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            if state.pending_approval.is_some() || state.pending_delete.is_some() {
                Style::new().fg(pal.warn)
            } else if focused {
                Style::new().fg(pal.accent)
            } else {
                Style::new().fg(pal.border)
            },
        );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if let Some(pending) = &state.pending_approval {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        frame.render_widget(
            Paragraph::new(format!(
                "Allow {} ({})?",
                pending.tool,
                truncate(&pending.arguments_summary, 70)
            ))
            .style(Style::new().fg(pal.warn).add_modifier(Modifier::BOLD)),
            parts[0],
        );
        let allow_btn = "[ Y Allow ]";
        let deny_btn = "[ N Deny ]";
        let aw = allow_btn.chars().count() as u16;
        let dw = deny_btn.chars().count() as u16;
        hb.approval_allow_btn = Some(Rect::new(parts[1].x, parts[1].y, aw, 1));
        hb.approval_deny_btn = Some(Rect::new(parts[1].x + aw + 2, parts[1].y, dw, 1));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    allow_btn,
                    Style::new()
                        .fg(pal.ok)
                        .bg(pal.chip_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    deny_btn,
                    Style::new()
                        .fg(pal.err)
                        .bg(pal.chip_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  (press y/n or click)", Style::new().fg(pal.muted)),
            ])),
            parts[1],
        );
        return;
    }

    if state.pending_delete.is_some() {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        frame.render_widget(
            Paragraph::new("Delete this session from the store?")
                .style(Style::new().fg(pal.warn).add_modifier(Modifier::BOLD)),
            parts[0],
        );
        let yes_btn = "[ Y Delete ]";
        let no_btn = "[ Cancel ]";
        let yw = yes_btn.chars().count() as u16;
        let nw = no_btn.chars().count() as u16;
        hb.delete_yes_btn = Some(Rect::new(parts[1].x, parts[1].y, yw, 1));
        hb.delete_no_btn = Some(Rect::new(parts[1].x + yw + 2, parts[1].y, nw, 1));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    yes_btn,
                    Style::new()
                        .fg(pal.err)
                        .bg(pal.chip_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(no_btn, Style::new().fg(pal.brand).bg(pal.chip_bg)),
            ])),
            parts[1],
        );
        return;
    }

    let prompt = if state.running { ". " } else { "> " };
    frame.render_widget(
        Paragraph::new(format!("{prompt}{}", state.composer)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn draw_status(frame: &mut Frame<'_>, state: &TuiState, area: Rect, pal: ThemePalette) {
    let text = if state.pending_approval.is_some() {
        "y / Click Allow, n / Esc / Click Deny, Ctrl-C quit"
    } else if state.pending_delete.is_some() {
        "y / Click Delete, any other key cancel"
    } else if state.active_modal.is_some() || state.palette_open {
        "Type to filter, Up/Down/Wheel select, Enter/Click run, Esc close"
    } else if state.running {
        "streaming... type+Enter steer live, empty Enter/Esc cancel, Ctrl-O tool outputs, Ctrl-C quit"
    } else if state.focus == Focus::SessionList {
        "Up/Down/j/k select, Enter/Click open, n new, d delete, Tab next, Ctrl-K palette"
    } else if state.focus == Focus::Transcript {
        "Up/Down/Wheel scroll, Click tool output, Ctrl-O toggle all, Tab/Esc composer, Ctrl-K palette"
    } else {
        "Enter send, / cmd, @ file/skill, Ctrl-P providers, Ctrl-M models, Ctrl-G hub, Ctrl-E files"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(format!(" {text}"), Style::new().fg(pal.muted))),
        area,
    );
}

fn shorten_path(path: &str, max_chars: usize) -> String {
    if path.chars().count() <= max_chars {
        return path.to_owned();
    }
    let tail: String = path
        .chars()
        .rev()
        .take(max_chars.saturating_sub(1))
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("~{tail}")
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
    use super::super::state::{Key, ModalKind, MouseKind, TuiState};
    use super::super::theme::LayoutHitboxes;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render_size(state: &TuiState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| super::draw(f, state)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn render(state: &TuiState) -> String {
        render_size(state, 80, 24)
    }

    #[test]
    fn renders_header_sessions_transcript_and_composer() {
        let mut st = TuiState::new();
        for c in "hallo".chars() {
            st.apply_key(Key::Char(c));
        }
        st.apply_key(Key::Enter);
        let text = render(&st);
        assert!(text.contains("hallo"), "user line missing:\n{text}");
        assert!(text.contains("Composer"), "composer box missing:\n{text}");
        assert!(text.contains("Sessions"), "session pane missing:\n{text}");
    }

    #[test]
    fn renders_markdown_bold_and_thinking() {
        let mut st = TuiState::new();
        st.apply_event(super::super::state::TurnEvent::TextDelta(
            "ein **fettest** Wort".to_owned(),
        ));
        st.apply_event(super::super::state::TurnEvent::ThinkingDelta(
            "plane nach".to_owned(),
        ));
        let text = render(&st);
        assert!(text.contains("fettest"), "bold text missing:\n{text}");
        assert!(text.contains("plane nach"), "thinking missing:\n{text}");
        st.apply_key(Key::CtrlT);
        let text = render(&st);
        assert!(!text.contains("plane nach"), "thinking leaked:\n{text}");
        assert!(text.contains("Ctrl-T"), "collapsed hint missing:\n{text}");
    }

    #[test]
    fn multiline_composer_grows_and_renders() {
        let mut st = TuiState::new();
        for c in "zeile1".chars() {
            st.apply_key(Key::Char(c));
        }
        st.apply_key(Key::ShiftEnter);
        for c in "zeile2".chars() {
            st.apply_key(Key::Char(c));
        }
        assert_eq!(super::composer_height(&st), 2);
        let text = render(&st);
        assert!(text.contains("zeile1"), "first line missing:\n{text}");
        assert!(text.contains("zeile2"), "second line missing:\n{text}");
    }

    #[test]
    fn wide_terminal_shows_opencode_context_sidebar_and_ctrl_k_palette() {
        let mut st = TuiState::new();
        st.model = "anthropic/claude-sonnet-4".into();
        st.cwd = "/workspace/demo".into();
        st.tool_names = vec!["fs.read".into(), "fs.edit".into()];
        let wide = render_size(&st, 120, 30);
        assert!(wide.contains("Context"), "context sidebar missing:\n{wide}");
        assert!(wide.contains("Command Palette") || wide.contains("Ctrl-K"));

        st.apply_key(Key::CtrlK);
        let with_palette = render_size(&st, 120, 30);
        assert!(
            with_palette.contains("Command Palette"),
            "palette missing:\n{with_palette}"
        );
    }

    #[test]
    fn hitboxes_cover_top_menu_and_providers_modal() {
        let mut st = TuiState::new();
        let backend = TestBackend::new(120, 32);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let mut hb = LayoutHitboxes::default();
        terminal
            .draw(|f| super::draw_with_hitboxes(f, &st, &mut hb))
            .expect("draw");
        assert!(!hb.top_buttons.is_empty());
        assert!(hb.sessions_pane.is_some());
        assert!(hb.transcript_pane.is_some());
        assert!(hb.composer_pane.is_some());

        let effects = st.apply_key(Key::CtrlP);
        assert!(!effects.is_empty());
        assert_eq!(st.active_modal, Some(ModalKind::Providers));
        terminal
            .draw(|f| super::draw_with_hitboxes(f, &st, &mut hb))
            .expect("draw providers");
        assert!(hb.modal_rect.is_some());
        assert!(!hb.modal_rows.is_empty());
        assert!(!hb.modal_buttons.is_empty());

        let _ = st.apply_mouse(MouseKind::ClickModalRow(0));
        assert_eq!(st.active_modal, Some(ModalKind::ProviderConnect));
    }
}
