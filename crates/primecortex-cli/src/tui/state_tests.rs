//! Headless tests for the pure TUI state machine: key transitions,
//! composer editing, approval flow, streaming append, tool cards and
//! session switching. No PTY, no crossterm, no ratatui involved.

use super::state::{
    Effect, Focus, Key, PendingApproval, TranscriptLine, TuiState, TurnEvent, messages_to_lines,
};
use primecortex_types::{ContentPart, Message, Role, Session};

fn translate_session(title: &str, updated_at: i64) -> Session {
    let mut s = Session::new_draft("fake", "fake-model", "/tmp");
    s.title = Some(title.to_owned());
    s.updated_at = updated_at;
    s
}

fn type_str(state: &mut TuiState, text: &str) {
    for c in text.chars() {
        state.apply_key(Key::Char(c));
    }
}

#[test]
fn typing_builds_composer_and_cursor_moves() {
    let mut st = TuiState::new();
    type_str(&mut st, "hallo welt");
    assert_eq!(st.composer, "hallo welt");
    assert_eq!(st.cursor, 10);
    st.apply_key(Key::Left);
    st.apply_key(Key::Backspace);
    assert_eq!(st.composer, "hallo wet");
    assert_eq!(st.cursor, 8);
    st.apply_key(Key::Char('x'));
    assert_eq!(st.composer, "hallo wext");
    st.apply_key(Key::Home);
    assert_eq!(st.cursor, 0);
    st.apply_key(Key::End);
    assert_eq!(st.cursor, 10);
}

#[test]
fn enter_submits_turn_and_shows_placeholder_rows() {
    let mut st = TuiState::new();
    type_str(&mut st, "sag hallo");
    let effects = st.apply_key(Key::Enter);
    assert_eq!(effects, vec![Effect::SubmitTurn("sag hallo".to_owned())]);
    assert!(st.running);
    assert!(st.composer.is_empty());
    assert_eq!(
        st.lines,
        vec![
            TranscriptLine::User("sag hallo".to_owned()),
            TranscriptLine::Assistant(String::new()),
        ]
    );
    // A second Enter while streaming cancels instead of submitting.
    let effects = st.apply_key(Key::Enter);
    assert_eq!(effects, vec![Effect::CancelTurn]);
    assert!(!st.running);
}

#[test]
fn empty_enter_opens_session_list() {
    let mut st = TuiState::new();
    let effects = st.apply_key(Key::Enter);
    assert!(effects.is_empty());
    assert_eq!(st.focus, Focus::SessionList);
}

#[test]
fn streaming_deltas_append_to_last_assistant_line() {
    let mut st = TuiState::new();
    type_str(&mut st, "hi");
    st.apply_key(Key::Enter);
    st.apply_event(TurnEvent::TextDelta("An".to_owned()));
    st.apply_event(TurnEvent::TextDelta("twort".to_owned()));
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::Assistant("Antwort".to_owned()))
    );
}

#[test]
fn text_delta_without_assistant_line_creates_one() {
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::TextDelta("solo".to_owned()));
    assert_eq!(st.lines, vec![TranscriptLine::Assistant("solo".to_owned())]);
}

#[test]
fn tool_started_and_finished_update_the_card() {
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::ToolStarted {
        name: "fs.read".to_owned(),
        args_summary: "\"a.txt\"".to_owned(),
    });
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::Tool {
            name: "fs.read".to_owned(),
            status: "running".to_owned(),
            args: "\"a.txt\"".to_owned(),
        })
    );
    st.apply_event(TurnEvent::ToolFinished {
        name: "fs.read".to_owned(),
        is_error: false,
    });
    match st.lines.last().expect("tool line") {
        TranscriptLine::Tool { status, .. } => assert_eq!(status, "ok"),
        other => panic!("expected tool card, got {other:?}"),
    }
    st.apply_event(TurnEvent::ToolFinished {
        name: "fs.read".to_owned(),
        is_error: true,
    });
    // Already finished: the second (stale) finish must not flip it.
    match st.lines.last().expect("tool line") {
        TranscriptLine::Tool { status, .. } => assert_eq!(status, "ok"),
        other => panic!("expected tool card, got {other:?}"),
    }
}

#[test]
fn approval_flow_y_allows_n_and_esc_deny() {
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::ApprovalRequested {
        tool: "shell.run".to_owned(),
        arguments_summary: "ls".to_owned(),
    });
    assert_eq!(
        st.pending_approval,
        Some(PendingApproval {
            tool: "shell.run".to_owned(),
            arguments_summary: "ls".to_owned(),
        })
    );
    // Unrelated keys are ignored while the question is open.
    assert!(st.apply_key(Key::Char('x')).is_empty());
    assert!(st.pending_approval.is_some());
    let effects = st.apply_key(Key::Char('y'));
    assert_eq!(effects, vec![Effect::AnswerApproval(true)]);
    assert!(st.pending_approval.is_none());

    st.apply_event(TurnEvent::ApprovalRequested {
        tool: "shell.run".to_owned(),
        arguments_summary: "rm x".to_owned(),
    });
    let effects = st.apply_key(Key::Char('N'));
    assert_eq!(effects, vec![Effect::AnswerApproval(false)]);
    assert!(st.pending_approval.is_none());

    st.apply_event(TurnEvent::ApprovalRequested {
        tool: "shell.run".to_owned(),
        arguments_summary: "rm y".to_owned(),
    });
    let effects = st.apply_key(Key::Esc);
    assert_eq!(effects, vec![Effect::AnswerApproval(false)]);
}

#[test]
fn ctrl_c_denies_pending_approval_and_quits() {
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::ApprovalRequested {
        tool: "shell.run".to_owned(),
        arguments_summary: "ls".to_owned(),
    });
    let effects = st.apply_key(Key::CtrlC);
    assert_eq!(effects, vec![Effect::AnswerApproval(false), Effect::Quit]);
    assert!(st.quit);
    assert!(st.pending_approval.is_none());
}

#[test]
fn q_on_empty_composer_quits_but_q_types_otherwise() {
    let mut st = TuiState::new();
    let effects = st.apply_key(Key::Char('q'));
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(st.quit);

    let mut st = TuiState::new();
    type_str(&mut st, "faq: ");
    assert!(!st.quit);
    st.apply_key(Key::Char('q'));
    assert_eq!(st.composer, "faq: q");
    assert!(!st.quit);
}

#[test]
fn n_on_empty_composer_starts_new_session() {
    let mut st = TuiState::new();
    let session = translate_session("alt", 10);
    st.load_transcript(session.id, vec![TranscriptLine::User("alt".to_owned())]);
    let effects = st.apply_key(Key::Char('n'));
    assert_eq!(effects, vec![Effect::NewSession]);
    assert!(st.active_session.is_none());
    assert!(st.lines.is_empty());
    assert_eq!(st.focus, Focus::Composer);
}

#[test]
fn session_list_navigation_and_enter_loads() {
    let mut st = TuiState::new();
    let a = translate_session("a", 30);
    let b = translate_session("b", 20);
    st.set_sessions(vec![a.clone(), b.clone()]);
    assert_eq!(st.apply_key(Key::Tab), Vec::<Effect>::new());
    assert_eq!(st.focus, Focus::SessionList);
    st.apply_key(Key::Down);
    assert_eq!(st.selected, 1);
    st.apply_key(Key::Down); // clamped at the end
    assert_eq!(st.selected, 1);
    st.apply_key(Key::Up);
    assert_eq!(st.selected, 0);
    // Already active: Enter just returns focus to the composer.
    st.apply_event(TurnEvent::SessionActivated { session_id: a.id });
    let effects = st.apply_key(Key::Enter);
    assert!(effects.is_empty());
    assert_eq!(st.focus, Focus::Composer);
    // Move to b and select it: the runtime must load its transcript.
    st.apply_key(Key::Tab);
    st.apply_key(Key::Down);
    let effects = st.apply_key(Key::Enter);
    assert_eq!(effects, vec![Effect::LoadSession(b.id)]);
    assert_eq!(st.focus, Focus::Composer);
}

#[test]
fn session_activated_syncs_the_highlight() {
    let mut st = TuiState::new();
    let a = translate_session("a", 30);
    let b = translate_session("b", 20);
    st.set_sessions(vec![a, b.clone()]);
    st.apply_event(TurnEvent::SessionActivated { session_id: b.id });
    assert_eq!(st.selected, 1);
    assert_eq!(st.active_session, Some(b.id));
}

#[test]
fn turn_finished_and_failed_clear_running() {
    let mut st = TuiState::new();
    st.running = true;
    st.apply_event(TurnEvent::TurnFinished {
        summary: "[done: 1 step]".to_owned(),
    });
    assert!(!st.running);
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System("[done: 1 step]".to_owned()))
    );

    st.running = true;
    st.apply_event(TurnEvent::TurnFailed {
        message: "boom".to_owned(),
    });
    assert!(!st.running);
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System("error: boom".to_owned()))
    );
}

#[test]
fn messages_map_to_lines_with_tool_outcomes() {
    let messages = vec![
        Message::user("lies a.txt"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentPart::Text {
                    text: "ich lese".to_owned(),
                },
                ContentPart::ToolCall {
                    id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                },
            ],
        },
        Message {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: "c1".to_owned(),
                name: "fs.read".to_owned(),
                content: serde_json::json!({"ok": true}),
                is_error: false,
            }],
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: "fertig".to_owned(),
            }],
        },
    ];
    let lines = messages_to_lines(&messages);
    assert_eq!(lines[0], TranscriptLine::User("lies a.txt".to_owned()));
    assert_eq!(lines[1], TranscriptLine::Assistant("ich lese".to_owned()));
    match &lines[2] {
        TranscriptLine::Tool { name, status, .. } => {
            assert_eq!(name, "fs.read");
            assert_eq!(status, "ok");
        }
        other => panic!("expected tool card, got {other:?}"),
    }
    assert_eq!(lines[3], TranscriptLine::Assistant("fertig".to_owned()));
}

#[test]
fn keys_after_quit_are_ignored() {
    let mut st = TuiState::new();
    st.apply_key(Key::CtrlC);
    assert!(st.quit);
    assert!(st.apply_key(Key::Char('y')).is_empty());
    assert!(st.composer.is_empty());
}
