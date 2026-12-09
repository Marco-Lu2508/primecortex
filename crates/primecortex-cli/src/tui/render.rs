//! Thin ratatui rendering of [`crate::tui::state::TuiState`]: layout
//! (session list | transcript | composer/status) and widget mapping only.
//! All decisions live in the state machine; this module only draws.

use super::state::{Focus, TranscriptLine, TuiState};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

/// Draw the whole TUI for one frame.
pub fn draw(frame: &mut Frame<'_>, state: &TuiState) {
    let area = frame.area();
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(area);
    let cols = Layout::horizontal([Constraint::Length(28), Constraint::Min(10)]).split(rows[1]);

    draw_header(frame, state, rows[0]);
    draw_sessions(frame, state, cols[0]);
    draw_transcript(frame, state, cols[1]);
    draw_composer(frame, state, rows[2]);
    draw_status(frame, state, rows[3]);

    // Hardware cursor follows the composer when that pane is focused.
    if state.focus == Focus::Composer && state.pending_approval.is_none() {
        let x = rows[2]
            .x
            .saturating_add(2)
            .saturating_add(state.cursor as u16);
        let max_x = rows[2].x.saturating_add(rows[2].width.saturating_sub(1));
        frame.set_cursor_position((x.min(max_x), rows[2].y + 1));
    }
}

fn draw_header(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let model = state
        .selected_session()
        .map_or_else(|| "—".to_owned(), |s| s.model.clone());
    let status = if state.running {
        "⏳ running"
    } else if state.pending_approval.is_some() {
        "❓ approval?"
    } else {
        "idle"
    };
    let line = Line::from(vec![
        Span::styled(" PrimeCortex", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(format!("  ·  {model}  ·  {status}")),
    ]);
    frame.render_widget(Paragraph::new(line), area);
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
            Style::new().fg(Color::Cyan)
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
                let style = if i == state.selected {
                    Style::new().add_modifier(Modifier::REVERSED)
                } else {
                    Style::new()
                };
                ListItem::new(format!("{marker} {short}")).style(style)
            })
            .collect()
    };
    let list = List::new(items).block(block);
    frame.render_widget(list, area);
}

fn draw_transcript(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let block = Block::default().title(" Chat ").borders(Borders::ALL);
    let mut lines: Vec<Line<'_>> = Vec::new();
    if state.lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages yet. Type below and press Enter.",
            Style::new().fg(Color::DarkGray),
        )));
    }
    for line in &state.lines {
        match line {
            TranscriptLine::User(text) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "you  ",
                        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(text.as_str()),
                ]));
            }
            TranscriptLine::Assistant(text) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "pc   ",
                        Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(text.as_str()),
                ]));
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
                lines.push(Line::from(Span::styled(
                    text.as_str(),
                    Style::new().fg(Color::DarkGray),
                )));
            }
        }
    }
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
        "running" => ("⏳", Color::Yellow),
        "ok" => ("✓", Color::Green),
        "error" => ("✗", Color::Red),
        "denied" => ("⊘", Color::Red),
        _ => ("·", Color::DarkGray),
    }
}

fn draw_composer(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let title = if state.pending_approval.is_some() {
        " Approval "
    } else if state.focus == Focus::SessionList {
        " Composer (Tab/Esc: back) "
    } else {
        " Composer "
    };
    let block = Block::default().title(title).borders(Borders::ALL);
    let text = match &state.pending_approval {
        Some(pending) => format!(
            "Allow {} ({})?  [y]es  [n]o",
            pending.tool,
            truncate(&pending.arguments_summary, 60)
        ),
        None => {
            let prompt = if state.running { "⏳ " } else { "> " };
            format!("{prompt}{}", state.composer)
        }
    };
    let style = if state.pending_approval.is_some() {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new()
    };
    frame.render_widget(Paragraph::new(text).block(block).style(style), area);
}

fn draw_status(frame: &mut Frame<'_>, state: &TuiState, area: ratatui::layout::Rect) {
    let text = if state.pending_approval.is_some() {
        "y = allow · n/Esc = deny · Ctrl-C = deny + quit"
    } else if state.running {
        "streaming… · Enter/Esc = cancel turn · Ctrl-C = quit · ↑/↓ scroll"
    } else if state.focus == Focus::SessionList {
        "↑/↓ select · Enter open · n new · q quit · Tab/Esc composer"
    } else {
        "Enter send · ↑/↓ scroll · Tab sessions · F5 refresh · n new (empty) · q/Ctrl-C quit"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(text, Style::new().fg(Color::DarkGray))),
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
}
