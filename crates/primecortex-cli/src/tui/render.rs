//! Thin ratatui rendering of [`crate::tui::state::TuiState`]: layout
//! (session list | transcript | composer/status) and widget mapping only.
//! All decisions live in the state machine; this module only draws.
//!
//! Layout facts the runtime needs for mouse mapping are exported as
//! constants ([`SESSION_LIST_WIDTH`], [`HEADER_HEIGHT`],
//! [`composer_height`]) so render and mouse translation cannot drift.

use super::markdown::parse_lines;
use super::state::{Focus, TranscriptLine, TuiState};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

/// Width of the session-list column.
pub const SESSION_LIST_WIDTH: u16 = 28;
/// Height of the header row.
pub const HEADER_HEIGHT: u16 = 1;
/// Height of the status row.
pub const STATUS_HEIGHT: u16 = 1;
/// Hard cap for the auto-sized composer (content rows).
pub const MAX_COMPOSER_ROWS: u16 = 6;

/// Theme tokens (basis only, no theme engine): accent marks the active
/// session / running state, warn marks approvals.
pub mod theme {
    use ratatui::style::{Color, Style};
    /// Accent for active session, running tools and the focused pane.
    pub const ACCENT: Color = Color::Blue;
    /// Warning for pending approvals.
    pub const WARN: Color = Color::Yellow;
    /// Muted text (thinking, hints, system notes).
    pub const MUTED: Color = Color::DarkGray;
    /// Success / user accent.
    pub const OK: Color = Color::Green;
    /// Error.
    pub const ERR: Color = Color::Red;
    /// Style of dimmed thinking rows.
    pub fn thinking() -> Style {
        Style::new()
            .fg(MUTED)
            .add_modifier(ratatui::style::Modifier::DIM)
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
    let cols = Layout::horizontal([Constraint::Length(SESSION_LIST_WIDTH), Constraint::Min(10)])
        .split(rows[1]);

    draw_header(frame, state, rows[0]);
    draw_sessions(frame, state, cols[0]);
    draw_transcript(frame, state, cols[1]);
    draw_composer(frame, state, rows[2]);
    draw_status(frame, state, rows[3]);

    // Hardware cursor follows the composer when that pane is focused:
    // line = newlines before the cursor, column = chars after the last.
    if state.focus == Focus::Composer && state.pending_approval.is_none() {
        let before: String = state.composer.chars().take(state.cursor).collect();
        let line_offset = before.matches('\n').count() as u16;
        let col_in_line = before
            .rsplit('\n')
            .next()
            .map_or(0, |s: &str| s.chars().count()) as u16;
        let prompt_len = 2u16; // "⏳ " / "> " both render width 2 incl. space
        let x = rows[2].x.saturating_add(1 + prompt_len + col_in_line);
        let max_x = rows[2].x.saturating_add(rows[2].width.saturating_sub(1));
        let y = rows[2].y.saturating_add(1 + line_offset);
        let max_y = rows[2].y.saturating_add(rows[2].height.saturating_sub(1));
        frame.set_cursor_position((x.min(max_x), y.min(max_y)));
    }
}

fn draw_header(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let model = if state.model.is_empty() {
        state
            .selected_session()
            .map_or_else(|| "—".to_owned(), |s| s.model.clone())
    } else {
        state.model.clone()
    };
    let status = if state.pending_approval.is_some() {
        Span::styled("❓ approval?", Style::new().fg(theme::WARN))
    } else if state.running {
        Span::styled("⏳ running", Style::new().fg(theme::ACCENT))
    } else {
        Span::raw("idle")
    };
    let mut parts = vec![
        Span::styled(" PrimeCortex", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(format!("  ·  {model}")),
        Span::raw("  ·  "),
    ];
    parts.push(status);
    if !state.reasoning_effort.is_empty() {
        parts.push(Span::raw(format!(
            "  ·  reasoning={}",
            state.reasoning_effort
        )));
    }
    frame.render_widget(Paragraph::new(Line::from(parts)), area);
}

fn draw_sessions(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let title = if state.focus == Focus::SessionList {
        " Sessions (focused) "
    } else {
        " Sessions "
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(if state.focus == Focus::SessionList {
            Style::new().fg(theme::ACCENT)
        } else {
            Style::new()
        });
    let items: Vec<ListItem<'_>> = if state.sessions.is_empty() {
        vec![ListItem::new("(no sessions yet — type a prompt)")]
    } else {
        state
            .sessions
            .iter()
            .enumerate()
            .map(|(i, session)| {
                let marker = if Some(session.id) == state.active_session {
                    "●"
                } else if i == state.selected {
                    "▸"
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
                if i == state.selected {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                ListItem::new(format!("{marker} {short}")).style(style)
            })
            .collect()
    };
    let list = List::new(items).block(block);
    frame.render_widget(list, area);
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
        lines.push(Line::from(Span::styled(
            "No messages yet. Type below and press Enter.",
            Style::new().fg(theme::MUTED),
        )));
    }
    for line in &state.lines {
        match line {
            TranscriptLine::User(text) => {
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "you  " } else { "     " }.to_owned(),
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
            }
            TranscriptLine::Assistant(text) => {
                if text.is_empty() {
                    continue; // streaming placeholder: no row until text lands
                }
                for (i, md) in parse_lines(text).into_iter().enumerate() {
                    let mut row: Vec<Span<'static>> = vec![Span::styled(
                        if i == 0 { "pc   " } else { "     " }.to_owned(),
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
            }
            TranscriptLine::Thinking(text) => {
                if state.show_thinking {
                    if text.is_empty() {
                        continue;
                    }
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "💭  " } else { "    " };
                        lines.push(Line::from(vec![
                            Span::styled(prefix.to_owned(), theme::thinking()),
                            Span::styled(part.to_owned(), theme::thinking()),
                        ]));
                    }
                } else if !text.trim().is_empty() {
                    lines.push(Line::from(Span::styled(
                        "💭 thinking hidden (Ctrl-T)".to_owned(),
                        theme::thinking(),
                    )));
                }
            }
            TranscriptLine::Tool { name, status, args } => {
                let (icon, color) = tool_icon(status);
                lines.push(Line::from(vec![
                    Span::styled(format!("{icon} {name} "), Style::new().fg(color)),
                    Span::styled(format!("[{status}]"), Style::new().fg(color)),
                    Span::raw(format!(" {args}")),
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

fn draw_transcript(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let block = Block::default().title(" Chat ").borders(Borders::ALL);
    let lines = transcript_lines(state);
    let total = lines.len();
    let viewport = usize::from(area.height.saturating_sub(2));
    // scroll = lines scrolled up from the tail; clamp so the first row
    // never starts past the content.
    let max_scroll = total.saturating_sub(viewport);
    let offset = max_scroll.saturating_sub(state.scroll);
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn tool_icon(status: &str) -> (&'static str, Color) {
    match status {
        "running" => ("⏳", theme::WARN),
        "ok" => ("✓", theme::OK),
        "error" => ("✗", theme::ERR),
        "denied" => ("⊘", theme::ERR),
        _ => ("·", theme::MUTED),
    }
}

fn draw_composer(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let title = if state.pending_approval.is_some() {
        " Approval "
    } else if state.pending_delete.is_some() {
        " Delete session? "
    } else if state.focus == Focus::SessionList {
        " Composer (Tab/Esc: back) "
    } else {
        " Composer "
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(
            if state.pending_approval.is_some() || state.pending_delete.is_some() {
                Style::new().fg(theme::WARN)
            } else {
                Style::new()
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
                let prompt = if state.running { "⏳ " } else { "> " };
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

fn draw_status(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let text = if state.pending_approval.is_some() {
        "y = allow · n/Esc = deny · Ctrl-C = deny + quit"
    } else if state.pending_delete.is_some() {
        "y = delete session · any other key = cancel"
    } else if state.running {
        "streaming… · Enter/Esc = cancel turn · Ctrl-C = quit · ↑/↓ scroll (empty composer) · Ctrl-T thinking"
    } else if state.focus == Focus::SessionList {
        "↑/↓ select · Enter open · n new · q quit · Tab/Esc composer · /help in composer"
    } else {
        "Enter send · Shift+Enter newline · ↑/↓ history/scroll · Ctrl-T thinking · Tab sessions · F5 refresh · /help"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(text, Style::new().fg(theme::MUTED))),
        area,
    );
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::super::state::{Key, TuiState};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render(state: &TuiState) -> String {
        let backend = TestBackend::new(80, 24);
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
        // Collapsed: thinking row placeholder instead of the text.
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
}
