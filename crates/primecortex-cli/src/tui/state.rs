//! Pure TUI state machine (reducer): key events and turn events in,
//! state transition + effects out. No terminal IO, no async, no ratatui —
//! the whole interaction contract is unit-testable headless.
//!
//! Keys are abstracted to [`Key`] so tests never need a PTY or crossterm
//! types. Effects are plain data ([`Effect`]): the runtime loop executes
//! them (start/cancel a turn, answer a pending approval, load a session
//! transcript from the store).

use primecortex_types::{Message, Session, SessionId};

/// One logical key press (mapped from crossterm by the runtime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Printable character (composer text or a shortcut letter).
    Char(char),
    /// Enter: submit the composer or confirm a session selection.
    Enter,
    /// Backspace: delete one composer char.
    Backspace,
    /// Delete: delete the composer char under the cursor.
    Delete,
    /// Cursor left in the composer.
    Left,
    /// Cursor right in the composer.
    Right,
    /// Move to the start of the composer line.
    Home,
    /// Move to the end of the composer line.
    End,
    /// Select the previous session / scroll up.
    Up,
    /// Select the next session / scroll down.
    Down,
    /// Page up in the transcript.
    PageUp,
    /// Page down in the transcript.
    PageDown,
    /// Ctrl-C / Ctrl-Q: quit (deny any pending approval, cancel any turn).
    CtrlC,
    /// Tab: focus the session list.
    Tab,
    /// Refresh the session list from the store.
    F5,
    /// Escape: cancel an approval (deny) or leave the session list.
    Esc,
    /// Decoder / IME / unknown events are ignored.
    Other,
}

/// What the reducer wants the runtime to do after a transition.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Run one turn with this exact composer text on the active session.
    SubmitTurn(String),
    /// Cancel the in-flight turn via its token.
    CancelTurn,
    /// Answer the pending approval (`true` = allow the gated tool).
    AnswerApproval(bool),
    /// Load the transcript of this session from the store and show it.
    LoadSession(SessionId),
    /// Refresh the session-list mirror from the store (`F5`).
    RefreshSessions,
    /// Create a fresh (empty) session view; the store row appears on the
    /// first submitted turn.
    NewSession,
    /// Quit the TUI (terminal already restored by the runtime).
    Quit,
}

/// One row in the transcript pane (user / assistant / tool / system).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptLine {
    /// A user message submitted in this or a previous session view.
    User(String),
    /// Assistant text (also the streaming buffer while a turn runs).
    Assistant(String),
    /// A tool call card: name plus lifecycle status.
    Tool {
        /// Tool name, e.g. `shell.run`.
        name: String,
        /// `running` / `ok` / `error` / `denied` / `cancelled`.
        status: String,
        /// Compact argument summary (empty when unknown).
        args: String,
    },
    /// A notice (turn outcome, error, hint).
    System(String),
}

/// A gated-tool question waiting for `y`/`n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// Tool name being gated.
    pub tool: String,
    /// Compact human summary of the arguments.
    pub arguments_summary: String,
}

/// Which pane the keyboard drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The composer input line (typing, submit).
    Composer,
    /// The session list (arrows + Enter to switch).
    SessionList,
}

/// Overall TUI state. Construct via [`TuiState::new`], mutate only via
/// [`TuiState::apply_key`] and [`TuiState::apply_event`].
/// (`Session` has no `PartialEq`, so this struct intentionally does not
/// derive it either.)
#[derive(Debug, Clone)]
pub struct TuiState {
    /// Sessions known to the store, newest first (mirror for rendering).
    pub sessions: Vec<Session>,
    /// Index into `sessions` of the highlighted/loaded session.
    pub selected: usize,
    /// The session whose transcript is shown (`None` = fresh/empty view).
    pub active_session: Option<SessionId>,
    /// Rendered transcript rows for the active session.
    pub lines: Vec<TranscriptLine>,
    /// Composer text being edited.
    pub composer: String,
    /// Composer cursor (char index, `0..=composer.chars().count()`).
    pub cursor: usize,
    /// Whether a turn is currently streaming.
    pub running: bool,
    /// Gated-tool question waiting for the user.
    pub pending_approval: Option<PendingApproval>,
    /// Focused pane.
    pub focus: Focus,
    /// Transcript scroll offset (lines from the bottom; 0 = tail).
    pub scroll: usize,
    /// Set once the user asked to quit; the runtime exits its loop.
    pub quit: bool,
}

impl TuiState {
    /// A fresh state: no sessions, empty transcript, composer focused.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            selected: 0,
            active_session: None,
            lines: Vec::new(),
            composer: String::new(),
            cursor: 0,
            running: false,
            pending_approval: None,
            focus: Focus::Composer,
            scroll: 0,
            quit: false,
        }
    }

    /// Replace the session list (e.g. after `SessionStore::list`) and
    /// clamp the selection into range.
    pub fn set_sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions;
        if self.selected >= self.sessions.len() {
            self.selected = self.sessions.len().saturating_sub(1);
        }
    }

    /// The currently highlighted session, if any.
    #[must_use]
    pub fn selected_session(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    /// Feed transcript rows loaded from the store (session switch).
    pub fn load_transcript(&mut self, session_id: SessionId, lines: Vec<TranscriptLine>) {
        self.active_session = Some(session_id);
        self.lines = lines;
        self.scroll = 0;
        self.composer.clear();
        self.cursor = 0;
        self.focus = Focus::Composer;
    }

    /// Start a fresh empty view (`n` shortcut / new session). The store
    /// row is created lazily by the first turn's sink.
    pub fn start_new_session(&mut self) {
        self.active_session = None;
        self.lines.clear();
        self.composer.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.focus = Focus::Composer;
        self.selected = 0;
    }

    /// Handle one key; returns the effects the runtime must execute.
    /// Approval questions take over the keyboard: `y`/`Y` allows,
    /// `n`/`N`/Esc denies, Ctrl-C denies + quits. While running, typing
    /// still edits the composer but Enter/Ctrl-C are the cancel path.
    pub fn apply_key(&mut self, key: Key) -> Vec<Effect> {
        if self.quit {
            return Vec::new();
        }
        // Ctrl-C / Ctrl-Q always exit: deny a pending approval first so a
        // blocked agent turn is released, cancel any running turn.
        if matches!(key, Key::CtrlC) {
            let mut effects = Vec::new();
            if self.pending_approval.take().is_some() {
                effects.push(Effect::AnswerApproval(false));
            }
            if self.running {
                self.running = false;
                effects.push(Effect::CancelTurn);
            }
            self.quit = true;
            effects.push(Effect::Quit);
            return effects;
        }

        if self.pending_approval.is_some() {
            return match key {
                Key::Char('y' | 'Y') => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(true)]
                }
                Key::Char('n' | 'N') | Key::Esc => {
                    self.pending_approval = None;
                    vec![Effect::AnswerApproval(false)]
                }
                _ => Vec::new(),
            };
        }

        match self.focus {
            Focus::SessionList => self.apply_key_session_list(key),
            Focus::Composer => self.apply_key_composer(key),
        }
    }

    fn apply_key_composer(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Char(c) => {
                // `q`/`n` shortcuts only on an empty composer: once the
                // user is typing, those letters are text, not commands.
                if self.composer.is_empty() && !self.running {
                    match c {
                        'q' => {
                            self.quit = true;
                            return vec![Effect::Quit];
                        }
                        'n' => {
                            self.start_new_session();
                            return vec![Effect::NewSession];
                        }
                        _ => {}
                    }
                }
                if c == 'q' && self.composer.is_empty() && self.running {
                    self.running = false;
                    self.quit = true;
                    return vec![Effect::CancelTurn, Effect::Quit];
                }
                self.insert_char(c);
                Vec::new()
            }
            Key::Backspace => {
                self.backspace();
                Vec::new()
            }
            Key::Delete => {
                self.delete_at_cursor();
                Vec::new()
            }
            Key::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Vec::new()
            }
            Key::Right => {
                let len = self.composer.chars().count();
                if self.cursor < len {
                    self.cursor += 1;
                }
                Vec::new()
            }
            Key::Home => {
                self.cursor = 0;
                Vec::new()
            }
            Key::End => {
                self.cursor = self.composer.chars().count();
                Vec::new()
            }
            Key::Enter => {
                if self.running {
                    // Enter while streaming cancels the turn (documented
                    // in the footer); the composer text is kept.
                    self.running = false;
                    return vec![Effect::CancelTurn];
                }
                let text = self.composer.trim().to_owned();
                if text.is_empty() {
                    // Empty Enter on an empty composer opens the session
                    // list instead of submitting nothing.
                    self.focus = Focus::SessionList;
                    return Vec::new();
                }
                self.composer.clear();
                self.cursor = 0;
                self.running = true;
                self.scroll = 0;
                self.lines.push(TranscriptLine::User(text.clone()));
                self.lines.push(TranscriptLine::Assistant(String::new()));
                vec![Effect::SubmitTurn(text)]
            }
            Key::Up | Key::PageUp => {
                self.scroll_up(key);
                Vec::new()
            }
            Key::Down | Key::PageDown => {
                self.scroll_down(key);
                Vec::new()
            }
            Key::Tab => {
                self.focus = Focus::SessionList;
                Vec::new()
            }
            Key::F5 => vec![Effect::RefreshSessions],
            Key::Esc => {
                if self.running {
                    self.running = false;
                    vec![Effect::CancelTurn]
                } else {
                    Vec::new()
                }
            }
            Key::CtrlC | Key::Other => Vec::new(),
        }
    }

    fn apply_key_session_list(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Up => {
                self.selected = self.selected.saturating_sub(1);
                Vec::new()
            }
            Key::Down => {
                if !self.sessions.is_empty() && self.selected + 1 < self.sessions.len() {
                    self.selected += 1;
                }
                Vec::new()
            }
            Key::Enter => {
                self.focus = Focus::Composer;
                match self.selected_session() {
                    Some(session) if Some(session.id) != self.active_session => {
                        vec![Effect::LoadSession(session.id)]
                    }
                    _ => Vec::new(),
                }
            }
            Key::Char('n') => {
                self.start_new_session();
                vec![Effect::NewSession]
            }
            Key::Char('q') => {
                self.quit = true;
                vec![Effect::Quit]
            }
            Key::Tab | Key::Esc => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            Key::F5 => vec![Effect::RefreshSessions],
            _ => Vec::new(),
        }
    }

    fn scroll_up(&mut self, key: Key) {
        let step = if matches!(key, Key::PageUp) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_add(step);
    }

    fn scroll_down(&mut self, key: Key) {
        let step = if matches!(key, Key::PageDown) { 10 } else { 1 };
        self.scroll = self.scroll.saturating_sub(step);
    }

    fn insert_char(&mut self, c: char) {
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.insert(idx, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor - 1);
        self.composer.remove(idx);
        self.cursor -= 1;
    }

    fn delete_at_cursor(&mut self) {
        if self.cursor >= self.composer.chars().count() {
            return;
        }
        let idx = byte_index_of_char(&self.composer, self.cursor);
        self.composer.remove(idx);
    }

    /// Feed one asynchronous event (observer / turn lifecycle) into the
    /// state. Pure with respect to IO: no effects are returned because
    /// turn events never trigger actions of their own.
    pub fn apply_event(&mut self, event: TurnEvent) {
        match event {
            TurnEvent::TextDelta(delta) => {
                if let Some(line) = self
                    .lines
                    .iter_mut()
                    .rev()
                    .find(|l| matches!(l, TranscriptLine::Assistant(_)))
                {
                    if let TranscriptLine::Assistant(text) = line {
                        text.push_str(&delta);
                    }
                } else {
                    self.lines.push(TranscriptLine::Assistant(delta));
                }
                self.scroll = 0;
            }
            TurnEvent::ToolStarted { name, args_summary } => {
                self.lines.push(TranscriptLine::Tool {
                    name,
                    status: "running".to_owned(),
                    args: args_summary,
                });
                self.scroll = 0;
            }
            TurnEvent::ToolFinished { name, is_error } => {
                let status = if is_error { "error" } else { "ok" };
                // Mark the most recent still-running card of this tool.
                for line in self.lines.iter_mut().rev() {
                    if let TranscriptLine::Tool {
                        name: n, status: s, ..
                    } = line
                    {
                        if *n == name && s == "running" {
                            *s = status.to_owned();
                            break;
                        }
                    }
                }
                self.scroll = 0;
            }
            TurnEvent::ApprovalRequested {
                tool,
                arguments_summary,
            } => {
                self.pending_approval = Some(PendingApproval {
                    tool,
                    arguments_summary,
                });
            }
            TurnEvent::TurnFinished { summary } => {
                self.running = false;
                if !summary.is_empty() {
                    self.lines.push(TranscriptLine::System(summary));
                }
                self.scroll = 0;
            }
            TurnEvent::TurnFailed { message } => {
                self.running = false;
                self.lines
                    .push(TranscriptLine::System(format!("error: {message}")));
                self.scroll = 0;
            }
            TurnEvent::SessionsLoaded(sessions) => {
                self.set_sessions(sessions);
            }
            TurnEvent::SessionActivated { session_id } => {
                self.active_session = Some(session_id);
                // Keep the highlight in sync with what is shown.
                if let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) {
                    self.selected = pos;
                }
            }
            TurnEvent::Notice(text) => {
                self.lines.push(TranscriptLine::System(text));
            }
        }
    }
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Byte index of the `char_idx`-th char (clamped to the end).
fn byte_index_of_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Events arriving from the agent run (observer / approver / lifecycle).
/// (`Session` has no `PartialEq`, so this enum derives only `Debug`/`Clone`.)
#[derive(Debug, Clone)]
pub enum TurnEvent {
    /// One streamed assistant text delta.
    TextDelta(String),
    /// A tool call started dispatching.
    ToolStarted {
        /// Tool name.
        name: String,
        /// Compact argument summary.
        args_summary: String,
    },
    /// A tool call finished dispatching.
    ToolFinished {
        /// Tool name.
        name: String,
        /// Whether the tool reported an error.
        is_error: bool,
    },
    /// A gated tool asked for approval; the keyboard now owns `y`/`n`.
    ApprovalRequested {
        /// Tool name.
        tool: String,
        /// Compact argument summary.
        arguments_summary: String,
    },
    /// The turn ended (cleanly, cancelled or budget-capped).
    TurnFinished {
        /// One-line outcome summary for the transcript (may be empty).
        summary: String,
    },
    /// The turn failed with an error.
    TurnFailed {
        /// Error message.
        message: String,
    },
    /// The session list was (re)loaded from the store.
    SessionsLoaded(Vec<Session>),
    /// A session became the active one (after first persisted turn).
    SessionActivated {
        /// Session id.
        session_id: SessionId,
    },
    /// A free-form notice line for the transcript.
    Notice(String),
}

/// Map stored messages to transcript rows (session switch / resume).
/// User and assistant text keep their text; tool calls become running-
/// style cards resolved by their result where present (ok/error).
#[must_use]
pub fn messages_to_lines(messages: &[Message]) -> Vec<TranscriptLine> {
    use primecortex_types::{ContentPart, Role};
    let mut lines = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::User(text));
                }
            }
            Role::Assistant => {
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => {
                            lines.push(TranscriptLine::Assistant(text.clone()));
                        }
                        ContentPart::ToolCall {
                            name, arguments, ..
                        } => {
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: "ok".to_owned(),
                                args: compact_json(arguments),
                            });
                        }
                        ContentPart::Thinking { .. } => {}
                        ContentPart::ToolResult { .. } => {}
                    }
                }
            }
            Role::Tool => {
                for part in &message.content {
                    if let ContentPart::ToolResult {
                        name,
                        is_error,
                        content,
                        ..
                    } = part
                    {
                        // Pair with the nearest unmatched card from the
                        // assistant message we just rendered.
                        let status = if *is_error { "error" } else { "ok" };
                        let mut paired = false;
                        for line in lines.iter_mut().rev() {
                            if let TranscriptLine::Tool {
                                name: n, status: s, ..
                            } = line
                            {
                                if *n == *name && s == "ok" {
                                    *s = status.to_owned();
                                    paired = true;
                                    break;
                                }
                            }
                        }
                        if !paired {
                            lines.push(TranscriptLine::Tool {
                                name: name.clone(),
                                status: status.to_owned(),
                                args: compact_json(content),
                            });
                        }
                    }
                }
            }
            Role::System => {
                let text = message.plain_text();
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::System(text));
                }
            }
        }
    }
    lines
}

/// Compact one-line JSON summary for tool cards / approval prompts.
#[must_use]
pub fn compact_json(value: &serde_json::Value) -> String {
    match value.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => command.to_owned(),
        None => {
            let text = value.to_string();
            text.chars().take(80).collect()
        }
    }
}
