//! OpenCode-style ratatui rendering of [`crate::tui::state::TuiState`]:
//! responsive 3-column layout (Sessions | Chat | Context Inspector),
//! crisp ASCII/box-drawing chrome (zero emojis), and a Ctrl-K Command Palette.
//!
//! Layout constants (`SESSION_LIST_WIDTH`, `HEADER_HEIGHT`, `composer_height`)
//! are exported so mouse hit-testing stays aligned with rendering.

use super::markdown::parse_lines;
use super::state::{Focus, PALETTE_ITEMS, TranscriptLine, TuiState};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};

/// Width of the session-list column.
pub const SESSION_LIST_WIDTH: u16 = 28;
/// Width of the right-hand Context Inspector column (when terminal >= 112 cols).
pub const CONTEXT_SIDEBAR_WIDTH: u16 = 30;
/// Minimum terminal width to show the right-hand Context Inspector.
pub const CONTEXT_SIDEBAR_MIN_COLS: u16 = 112;
/// Height of the header row.
pub const HEADER_HEIGHT: u16 = 1;
/// Height of the status row.
pub const STATUS_HEIGHT: u16 = 1;
/// Hard cap for the auto-sized composer (content rows).
pub const MAX_COMPOSER_ROWS: u16 = 6;

/// Terminal color tokens aligned with `design-system/primecortex/MASTER.md`.
pub mod theme {
    use ratatui::style::{Color, Modifier, Style};
    /// Rust-copper primary brand accent.
    pub const ACCENT: Color = Color::Rgb(200, 109, 68);
    /// Secondary highlight for model/active identifiers.
    pub const BRAND: Color = Color::White;
    /// Warning / approval / in-progress highlight.
    pub const WARN: Color = Color::Yellow;
    /// Muted chrome / secondary labels.
    pub const MUTED: Color = Color::DarkGray;
    /// Success / completed.
    pub const OK: Color = Color::Green;
    /// Error / denied.
    pub const ERR: Color = Color::Red;
    /// Border color for unfocused panes.
    pub const BORDER: Color = Color::DarkGray;
    /// Dimmed thinking style.
    pub fn thinking() -> Style {
        Style::new().fg(MUTED).add_modifier(Modifier::DIM)
    }
}

/// Composer content height (auto-resize): newlines + 1, capped.
#[must_use]
pub fn composer_height(state: &TuiState) -> u16 {
    let rows = state.composer.matches('\n').count() as u16 + 1;
    rows.clamp(1, MAX_COMPOSER_ROWS)
}

/// Draw the whole TUI for one frame.
pub fn draw(frame: &mut Frame<'_>, state: &TuiState) {
    let area = frame.area();
    let constraints = [
        Constraint::Length(HEADER_HEIGHT),
        Constraint::Min(3),
        Constraint::Length(composer_height(state) + 2),
        Constraint::Length(STATUS_HEIGHT),
    ];
    let rows = Layout::vertical(constraints).split(area);
    let show_context = area.width >= CONTEXT_SIDEBAR_MIN_COLS;
    let cols = if show_context {
        Layout::horizontal([
            Constraint::Length(SESSION_LIST_WIDTH),
            Constraint::Min(20),
            Constraint::Length(CONTEXT_SIDEBAR_WIDTH),
        ])
        .split(rows[1])
    } else {
        Layout::horizontal([Constraint::Length(SESSION_LIST_WIDTH), Constraint::Min(10)])
            .split(rows[1])
    };

    draw_header(frame, state, rows[0]);
    draw_sessions(frame, state, cols[0]);
    draw_transcript(frame, state, cols[1]);
    if show_context {
        draw_context_sidebar(frame, state, cols[2]);
    }
    draw_composer(frame, state, rows[2]);
    draw_status(frame, state, rows[3]);

    if state.palette_open {
        draw_palette_modal(frame, state, area);
    }

    // Hardware cursor follows the composer when focused and no modal owns keys.
    if state.focus == Focus::Composer
        && state.pending_approval.is_none()
        && state.pending_delete.is_none()
        && !state.palette_open
    {
        let before: String = state.composer.chars().take(state.cursor).collect();
        let line_offset = before.matches('\n').count() as u16;
        let col_in_line = before
            .rsplit('\n')
            .next()
            .map_or(0, |s: &str| s.chars().count()) as u16;
        let prompt_len = 2u16; // "> " and ". " both render width 2 incl. space
        let x = rows[2].x.saturating_add(1 + prompt_len + col_in_line);
        let max_x = rows[2].x.saturating_add(rows[2].width.saturating_sub(1));
        let y = rows[2].y.saturating_add(1 + line_offset);
        let max_y = rows[2].y.saturating_add(rows[2].height.saturating_sub(1));
        frame.set_cursor_position((x.min(max_x), y.min(max_y)));
    }
}

fn draw_header(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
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
            Style::new().fg(theme::WARN).add_modifier(Modifier::BOLD),
        )
    } else if state.running {
        Span::styled(
            "streaming",
            Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("ready", Style::new().fg(theme::OK))
    };
    let mut parts = vec![
        Span::styled(
            " PrimeCortex ",
            Style::new()
                .fg(Color::White)
                .bg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            model,
            Style::new().fg(theme::BRAND).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  [{}]", state.profile),
            Style::new().fg(theme::MUTED),
        ),
        Span::styled("  |  ", Style::new().fg(theme::BORDER)),
        status,
    ];
    if !state.reasoning_effort.is_empty() {
        parts.push(Span::styled(
            format!("  |  reasoning: {}", state.reasoning_effort),
            Style::new().fg(theme::MUTED),
        ));
    }
    if !state.cwd.is_empty() && area.width >= 90 {
        let short_cwd = shorten_path(&state.cwd, 28);
        parts.push(Span::styled(
            format!("  |  {short_cwd}"),
            Style::new().fg(theme::MUTED),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(parts)), area);
}

fn draw_sessions(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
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
            Style::new().fg(theme::ACCENT)
        } else {
            Style::new().fg(theme::BORDER)
        });
    let items: Vec<ListItem<'_>> = if state.sessions.is_empty() {
        vec![ListItem::new(Span::styled(
            "  No sessions yet",
            Style::new().fg(theme::MUTED),
        ))]
    } else {
        state
            .sessions
            .iter()
            .enumerate()
            .map(|(i, session)| {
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
                let short: String = label.chars().take(22).collect();
                let mut style = Style::new();
                if Some(session.id) == state.active_session {
                    style = style.fg(theme::ACCENT).add_modifier(Modifier::BOLD);
                }
                if i == state.selected && focused {
                    style = style.add_modifier(Modifier::REVERSED);
                } else if i == state.selected {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                ListItem::new(format!("{marker} {short}")).style(style)
            })
            .collect()
    };
    frame.render_widget(List::new(items).block(block), area);
}

fn draw_context_sidebar(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let block = Block::default()
        .title(" Context ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER));
    let mut lines: Vec<Line<'static>> = Vec::new();
    let model = if state.model.is_empty() {
        "-"
    } else {
        state.model.as_str()
    };
    lines.push(Line::from(vec![
        Span::styled("Model   ", Style::new().fg(theme::MUTED)),
        Span::styled(truncate(model, 18), Style::new().fg(theme::BRAND)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Profile ", Style::new().fg(theme::MUTED)),
        Span::styled(state.profile.clone(), Style::new().fg(theme::OK)),
    ]));
    if !state.cwd.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("CWD     ", Style::new().fg(theme::MUTED)),
            Span::raw(shorten_path(&state.cwd, 18)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("Tools ({})", state.tool_names.len()),
        Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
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
        if shown.len() >= 8 {
            break;
        }
        if !shown.contains(&name.as_str()) {
            shown.push(name.as_str());
        }
    }
    for name in shown {
        lines.push(Line::from(Span::styled(
            format!(" - {name}"),
            Style::new().fg(theme::MUTED),
        )));
    }
    if state.tool_names.len() > 8 {
        lines.push(Line::from(Span::styled(
            format!(" +{} more (/tools)", state.tool_names.len() - 8),
            Style::new().fg(theme::MUTED),
        )));
    }
    if !state.last_usage.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Last Turn",
            Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            truncate(&state.last_usage, 26),
            Style::new().fg(theme::MUTED),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Keys",
        Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
    )));
    for (k, d) in [
        ("^K", "palette"),
        ("^T", "thinking"),
        ("Tab", "sessions"),
        ("/new", "new chat"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!(" {k:<5}"), Style::new().fg(theme::WARN)),
            Span::styled(d, Style::new().fg(theme::MUTED)),
        ]));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn md_spans(text: &str, base_style: Style) -> Vec<Line<'static>> {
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
                            style = style.fg(theme::OK);
                        }
                        Span::styled(s.text, style)
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn transcript_lines(state: &TuiState) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if state.lines.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(
                "PrimeCortex",
                Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                if state.model.is_empty() {
                    "terminal agent".to_owned()
                } else {
                    state.model.clone()
                },
                Style::new().fg(theme::ACCENT),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            "   ─────────────────────────────────────────",
            Style::new().fg(theme::BORDER),
        )));
        for (k1, d1, k2, d2) in [
            ("Ctrl-K", "Commands   ", "Tab  ", "Sessions"),
            ("Ctrl-T", "Thinking   ", "@file", "Attach file"),
            ("/new  ", "New session", "/help", "Shortcuts"),
        ] {
            lines.push(Line::from(vec![
                Span::raw("   "),
                Span::styled(
                    k1,
                    Style::new().fg(theme::WARN).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {d1}  "), Style::new().fg(theme::MUTED)),
                Span::styled(
                    k2,
                    Style::new().fg(theme::WARN).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {d2}"), Style::new().fg(theme::MUTED)),
            ]));
        }
        return lines;
    }
    for line in &state.lines {
        match line {
            TranscriptLine::User(text) => {
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "┃ you  " } else { "┃      " }.to_owned(),
                        Style::new().fg(theme::OK).add_modifier(Modifier::BOLD),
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
                            style = style.fg(theme::ACCENT);
                        }
                        row.push(Span::styled(s.text, style));
                    }
                    lines.push(Line::from(row));
                }
                lines.push(Line::from(""));
            }
            TranscriptLine::Assistant(text) => {
                if text.is_empty() {
                    continue;
                }
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "┃ pc   " } else { "┃      " }.to_owned(),
                        Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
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
                            style = style.fg(theme::OK);
                        }
                        row.push(Span::styled(s.text, style));
                    }
                    lines.push(Line::from(row));
                }
                lines.push(Line::from(""));
            }
            TranscriptLine::Thinking(text) => {
                if state.show_thinking {
                    if text.is_empty() {
                        continue;
                    }
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "  think " } else { "        " };
                        lines.push(Line::from(vec![
                            Span::styled(prefix.to_owned(), theme::thinking()),
                            Span::styled(part.to_owned(), theme::thinking()),
                        ]));
                    }
                } else if !text.trim().is_empty() {
                    lines.push(Line::from(Span::styled(
                        "  think hidden (Ctrl-T)".to_owned(),
                        theme::thinking(),
                    )));
                }
            }
            TranscriptLine::Tool { name, status, args } => {
                let (marker, color) = tool_marker(status);
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {marker} {name} "),
                        Style::new().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("[{status}]"), Style::new().fg(color)),
                    Span::styled(
                        format!(" {}", truncate(args, 72)),
                        Style::new().fg(theme::MUTED),
                    ),
                ]));
            }
            TranscriptLine::System(text) => {
                for md in md_spans(text, Style::new().fg(theme::MUTED)) {
                    lines.push(md);
                }
            }
        }
    }
    lines
}

fn draw_transcript(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let block = Block::default()
        .title(" Chat ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER));
    let lines = transcript_lines(state);
    let total = lines.len();
    let viewport = usize::from(area.height.saturating_sub(2));
    let max_scroll = total.saturating_sub(viewport);
    let offset = max_scroll.saturating_sub(state.scroll);
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn tool_marker(status: &str) -> (&'static str, Color) {
    match status {
        "running" => ("*", theme::WARN),
        "ok" => ("+", theme::OK),
        "error" => ("!", theme::ERR),
        "denied" => ("x", theme::ERR),
        _ => ("-", theme::MUTED),
    }
}

fn draw_composer(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let title = if state.pending_approval.is_some() {
        " Approval Required "
    } else if state.pending_delete.is_some() {
        " Confirm Delete "
    } else if state.focus == Focus::SessionList {
        " Composer (Tab/Esc: back) "
    } else {
        " Composer "
    };
    let focused = state.focus == Focus::Composer && !state.palette_open;
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            if state.pending_approval.is_some() || state.pending_delete.is_some() {
                Style::new().fg(theme::WARN)
            } else if focused {
                Style::new().fg(theme::ACCENT)
            } else {
                Style::new().fg(theme::BORDER)
            },
        );
    let (text, style) = match &state.pending_approval {
        Some(pending) => (
            format!(
                "Allow {} ({})?  [y]es  [n]o",
                pending.tool,
                truncate(&pending.arguments_summary, 60)
            ),
            Style::new().fg(theme::WARN),
        ),
        None => match state.pending_delete {
            Some(_) => (
                "Delete this session from the store?  [y]es  [any key] cancel".to_owned(),
                Style::new().fg(theme::WARN),
            ),
            None => {
                let prompt = if state.running { ". " } else { "> " };
                (format!("{prompt}{}", state.composer), Style::new())
            }
        },
    };
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(block)
            .style(style),
        area,
    );
}

fn draw_palette_modal(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let w = area.width.clamp(12, 54).min(area.width);
    let h = (PALETTE_ITEMS.len() as u16 + 2).min(area.height.saturating_sub(2));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let modal = Rect::new(x, y, w, h);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(" Command Palette (Enter: run, Esc: close) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::ACCENT));
    let items: Vec<ListItem<'_>> = PALETTE_ITEMS
        .iter()
        .enumerate()
        .map(|(i, (label, hint))| {
            let mut style = Style::new();
            if i == state.palette_selected {
                style = style
                    .fg(Color::White)
                    .bg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD);
            }
            ListItem::new(format!(" {label:<30} {hint}")).style(style)
        })
        .collect();
    frame.render_widget(List::new(items).block(block), modal);
}

fn draw_status(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    let text = if state.pending_approval.is_some() {
        "y allow, n/Esc deny, Ctrl-C quit"
    } else if state.pending_delete.is_some() {
        "y delete, any other key cancel"
    } else if state.palette_open {
        "Up/Down select, Enter execute, Esc/Ctrl-K close"
    } else if state.running {
        "streaming... Enter/Esc cancel, Ctrl-K palette, Ctrl-T thinking, Ctrl-C quit"
    } else if state.focus == Focus::SessionList {
        "Up/Down select, Enter open, n new, Tab/Esc composer, Ctrl-K palette, q quit"
    } else {
        "Enter send, Shift+Enter newline, Ctrl-K palette, Ctrl-T thinking, Tab sessions, /help"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(
            format!(" {text}"),
            Style::new().fg(theme::MUTED),
        )),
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
    use super::super::state::{Key, TuiState};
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
}
