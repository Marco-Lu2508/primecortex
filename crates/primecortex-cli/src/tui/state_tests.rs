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

fn run_slash(state: &mut TuiState, text: &str) -> Vec<Effect> {
    type_str(state, text);
    state.apply_key(Key::Enter)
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
    // CLI-6: the turn stays `running`+`cancelling` until its
    // TurnDone lands (submit blocked in between).
    let effects = st.apply_key(Key::Enter);
    assert_eq!(effects, vec![Effect::CancelTurn]);
    assert!(st.running && st.cancelling);
    st.apply_event(TurnEvent::TurnFinished {
        summary: "[cancelled]".to_owned(),
    });
    assert!(!st.running && !st.cancelling);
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

#[test]
fn shift_enter_inserts_newline_and_enter_submits_multiline() {
    let mut st = TuiState::new();
    type_str(&mut st, "zeile1");
    st.apply_key(Key::ShiftEnter);
    type_str(&mut st, "zeile2");
    assert_eq!(st.composer, "zeile1\nzeile2");
    let effects = st.apply_key(Key::Enter);
    assert_eq!(
        effects,
        vec![Effect::SubmitTurn("zeile1\nzeile2".to_owned())]
    );
    assert_eq!(st.history, vec!["zeile1\nzeile2"]);
}

#[test]
fn history_up_down_browses_and_restores_draft() {
    let mut st = TuiState::new();
    for prompt in ["erst", "zweit"] {
        type_str(&mut st, prompt);
        st.apply_key(Key::Enter);
        st.apply_event(TurnEvent::TurnFinished {
            summary: String::new(),
        });
        st.apply_event(TurnEvent::TextDelta("x".to_owned()));
    }
    type_str(&mut st, "entwurf");
    st.apply_key(Key::Up);
    assert_eq!(st.composer, "zweit");
    st.apply_key(Key::Up);
    assert_eq!(st.composer, "erst");
    st.apply_key(Key::Up); // clamped at oldest
    assert_eq!(st.composer, "erst");
    st.apply_key(Key::Down);
    assert_eq!(st.composer, "zweit");
    st.apply_key(Key::Down); // back to the parked draft
    assert_eq!(st.composer, "entwurf");
    assert!(st.history_index.is_none());
}

#[test]
fn slash_help_new_sessions_clear_quit() {
    let mut st = TuiState::new();
    let effects = run_slash(&mut st, "/help");
    assert!(effects.is_empty());
    assert!(st.lines.iter().any(|l| matches!(
        l,
        TranscriptLine::System(t) if t.contains("/quit")
    )));

    let effects = run_slash(&mut st, "/new");
    assert_eq!(effects, vec![Effect::NewSession]);

    let effects = run_slash(&mut st, "/sessions");
    assert_eq!(effects, vec![Effect::ShowSessions]);
    assert_eq!(st.focus, Focus::SessionList);

    st.apply_key(Key::Tab); // back to composer
    let effects = run_slash(&mut st, "/clear");
    assert!(effects.is_empty());
    assert!(st.lines.is_empty());

    let effects = run_slash(&mut st, "/quit");
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(st.quit);
}

#[test]
fn slash_fork_and_delete_require_active_session() {
    let mut st = TuiState::new();
    assert!(run_slash(&mut st, "/fork").is_empty());
    assert!(st.pending_delete.is_none());
    assert!(run_slash(&mut st, "/delete").is_empty());
    assert!(st.pending_delete.is_none());

    let session = translate_session("a", 10);
    st.load_transcript(session.id, Vec::new());
    let effects = run_slash(&mut st, "/fork");
    assert_eq!(effects, vec![Effect::ForkSession(session.id)]);

    let effects = run_slash(&mut st, "/delete");
    assert!(effects.is_empty(), "delete must wait for confirmation");
    assert_eq!(st.pending_delete, Some(session.id));
    // Any non-y key cancels.
    assert!(st.apply_key(Key::Char('n')).is_empty());
    assert!(st.pending_delete.is_none());

    let _ = run_slash(&mut st, "/delete");
    let effects = st.apply_key(Key::Char('y'));
    assert_eq!(effects, vec![Effect::DeleteSession(session.id)]);
}

#[test]
fn slash_model_reasoning_tools() {
    let mut st = TuiState::new();
    st.model = "alt-model".to_owned();
    st.reasoning_effort = "max".to_owned();
    st.tool_names = vec!["fs.read".to_owned(), "shell.run".to_owned()];

    let effects = run_slash(&mut st, "/model neu/model");
    assert_eq!(effects, vec![Effect::SetModel("neu/model".to_owned())]);
    assert_eq!(st.model, "neu/model");

    // Bare /model shows the current value without an effect.
    assert!(run_slash(&mut st, "/model").is_empty());

    let effects = run_slash(&mut st, "/reasoning low");
    assert_eq!(effects, vec![Effect::SetReasoning("low".to_owned())]);
    assert_eq!(st.reasoning_effort, "low");

    // Unknown effort is refused.
    assert!(run_slash(&mut st, "/reasoning turbo").is_empty());
    assert_eq!(st.reasoning_effort, "low");

    let _ = run_slash(&mut st, "/tools");
    assert!(st.lines.iter().any(|l| matches!(
        l,
        TranscriptLine::System(t) if t.contains("fs.read") && t.contains("shell.run")
    )));

    // Unknown command is a notice, not a turn.
    let effects = run_slash(&mut st, "/wasistdas");
    assert!(effects.is_empty());
    assert!(!st.running);
}

#[test]
fn slash_command_refused_while_running() {
    let mut st = TuiState::new();
    st.running = true;
    let effects = run_slash(&mut st, "/quit");
    assert!(effects.is_empty(), "no quit while running via slash");
    assert!(!st.quit);
    assert!(st.running, "refused command must not cancel the turn");
}

#[test]
fn thinking_deltas_append_and_ctrl_t_toggles() {
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::ThinkingDelta("plane ".to_owned()));
    st.apply_event(TurnEvent::ThinkingDelta("nach".to_owned()));
    assert_eq!(
        st.lines,
        vec![TranscriptLine::Thinking("plane nach".to_owned())]
    );
    st.apply_event(TurnEvent::TextDelta("Antwort".to_owned()));
    st.apply_event(TurnEvent::ThinkingDelta("neu".to_owned()));
    assert_eq!(st.lines[2], TranscriptLine::Thinking("neu".to_owned()));
    assert!(st.show_thinking);
    st.apply_key(Key::CtrlT);
    assert!(!st.show_thinking);
    st.apply_key(Key::CtrlT);
    assert!(st.show_thinking);
}

#[test]
fn stored_thinking_maps_to_thinking_lines() {
    let messages = vec![Message {
        role: Role::Assistant,
        content: vec![ContentPart::Thinking {
            text: "gedacht".to_owned(),
        }],
    }];
    assert_eq!(
        messages_to_lines(&messages),
        vec![TranscriptLine::Thinking("gedacht".to_owned())]
    );
}

#[test]
fn mouse_wheel_and_clicks_drive_reducer() {
    use super::state::MouseKind;
    let mut st = TuiState::new();
    let a = translate_session("a", 30);
    let b = translate_session("b", 20);
    st.set_sessions(vec![a.clone(), b.clone()]);
    assert!(st.apply_mouse(MouseKind::ScrollUp).is_empty());
    assert_eq!(st.scroll, 3);
    assert!(st.apply_mouse(MouseKind::ScrollDown).is_empty());
    assert_eq!(st.scroll, 0);
    // Click on row 1 (b, not active): focus session list + load effect.
    let effects = st.apply_mouse(MouseKind::ClickSession(1));
    assert_eq!(effects, vec![Effect::LoadSession(b.id)]);
    assert_eq!(st.selected, 1);
    assert_eq!(st.focus, Focus::SessionList);
    // Click composer refocuses; out-of-range session click is a no-op.
    assert!(st.apply_mouse(MouseKind::ClickComposer).is_empty());
    assert_eq!(st.focus, Focus::Composer);
    assert!(st.apply_mouse(MouseKind::ClickSession(99)).is_empty());
}

#[test]
fn mouse_and_keyboard_drive_providers_connect_hub_and_approvals() {
    use super::state::{ModalKind, MouseKind};
    use super::theme::{HubTab, ModalButton, TopMenuAction};
    let mut st = TuiState::new();

    // Top menu click opens Providers modal.
    let effects = st.apply_mouse(MouseKind::ClickTopMenu(TopMenuAction::Providers));
    assert_eq!(effects, vec![Effect::RefreshHubData]);
    assert_eq!(st.active_modal, Some(ModalKind::Providers));

    // Filter providers to "groq" and open connect form.
    type_str(&mut st, "groq");
    assert_eq!(st.filtered_provider_indices().len(), 1);
    st.apply_key(Key::Enter);
    assert_eq!(st.active_modal, Some(ModalKind::ProviderConnect));
    assert_eq!(st.connect_form.provider_id, "groq");

    // Enter API key + save via modal button click.
    type_str(&mut st, "gsk-secret-12345");
    let effects = st.apply_mouse(MouseKind::ClickModalButton(ModalButton::Primary));
    assert!(matches!(
        effects.as_slice(),
        [Effect::SaveProvider { id, activate: true, .. }] if id == "groq"
    ));
    assert!(st.active_modal.is_none());

    // Ctrl-G opens Hermes Hub, Tab/click switches to Skills, Esc closes.
    let _ = st.apply_key(Key::CtrlG);
    assert_eq!(st.active_modal, Some(ModalKind::Hub(HubTab::Plugins)));
    let _ = st.apply_mouse(MouseKind::ClickHubTab(HubTab::Skills));
    assert_eq!(st.active_modal, Some(ModalKind::Hub(HubTab::Skills)));
    let _ = st.apply_key(Key::Esc);
    assert!(st.active_modal.is_none());

    // Inline approval button click works identically to y/n keys.
    st.apply_event(TurnEvent::ApprovalRequested {
        tool: "shell.run".to_owned(),
        arguments_summary: "ls".to_owned(),
    });
    let effects = st.apply_mouse(MouseKind::ClickApproval(true));
    assert_eq!(effects, vec![Effect::AnswerApproval(true)]);
    assert!(st.pending_approval.is_none());
}

#[test]
fn autocomplete_steer_tool_output_and_custom_provider_flow() {
    use super::state::{ModalKind, MouseKind};
    let mut st = TuiState::new();
    st.apply_event(TurnEvent::WorkspaceFilesLoaded(vec![
        "src/main.rs".to_owned(),
        "README.md".to_owned(),
    ]));

    // 1. Slash autocomplete popup & Tab completion.
    type_str(&mut st, "/co");
    let ac = st.autocomplete_items();
    assert!(ac.iter().any(|(c, _)| c == "/connect"));
    st.apply_key(Key::Tab);
    assert_eq!(st.composer, "/connect");
    st.apply_key(Key::Esc);
    assert!(st.composer.is_empty());

    // 2. `@file` autocomplete popup & click insertion.
    type_str(&mut st, "check @main");
    let ac = st.autocomplete_items();
    assert!(ac.iter().any(|(c, _)| c == "@file:src/main.rs"));
    st.apply_mouse(MouseKind::ClickAutocomplete(0));
    assert!(st.composer.contains("@file:src/main.rs"));

    // 3. Running turn: non-empty Enter steers live instead of cancelling!
    st.composer.clear();
    st.cursor = 0;
    type_str(&mut st, "start turn");
    let eff = st.apply_key(Key::Enter);
    assert_eq!(eff, vec![Effect::SubmitTurn("start turn".to_owned())]);
    assert!(st.running);
    type_str(&mut st, "focus on tests");
    let eff = st.apply_key(Key::Enter);
    assert_eq!(eff, vec![Effect::SteerTurn("focus on tests".to_owned())]);
    assert!(st.running, "steering must keep turn running");

    // Empty Enter during running turn cancels cleanly.
    // CLI-6: cancelling until the turn's TurnDone lands.
    let eff = st.apply_key(Key::Enter);
    assert_eq!(eff, vec![Effect::CancelTurn]);
    assert!(st.running && st.cancelling);
    st.apply_event(TurnEvent::TurnFinished {
        summary: "[cancelled]".to_owned(),
    });

    // 4. Tool output preview & click/Ctrl-O collapse toggle.
    st.apply_event(TurnEvent::ToolStarted {
        name: "shell.run".to_owned(),
        args_summary: "cargo test".to_owned(),
    });
    st.apply_event(TurnEvent::ToolOutput {
        name: "shell.run".to_owned(),
        output: "all 42 tests ok".to_owned(),
    });
    let tool_idx = st
        .lines
        .iter()
        .position(|l| matches!(l, TranscriptLine::Tool { .. }))
        .expect("tool line");
    assert_eq!(st.tool_outputs.get(&tool_idx).map(|x| x.1), Some(false));
    st.apply_mouse(MouseKind::ClickToolRow(tool_idx));
    assert_eq!(st.tool_outputs.get(&tool_idx).map(|x| x.1), Some(true));
    st.apply_key(Key::CtrlO);
    assert_eq!(st.tool_outputs.get(&tool_idx).map(|x| x.1), Some(true));

    // 5. Custom provider modal saves custom endpoint.
    st.open_modal(ModalKind::Providers);
    st.apply_key(Key::Char('c'));
    assert_eq!(st.active_modal, Some(ModalKind::CustomProvider));
    type_str(&mut st, "local-vllm");
    let effects = st.apply_key(Key::Enter);
    assert!(matches!(
        effects.as_slice(),
        [Effect::SaveCustomProvider { id, .. }] if id == "local-vllm"
    ));

    // 6. Bracketed paste inserts atomically into composer and provider connect form.
    st.apply_key(Key::Paste("pasted line 1\npasted line 2".to_owned()));
    assert!(st.composer.contains("pasted line 1\npasted line 2"));
    st.open_modal(ModalKind::Providers);
    st.apply_key(Key::Enter);
    assert_eq!(st.active_modal, Some(ModalKind::ProviderConnect));
    st.apply_key(Key::Paste("sk-pasted-key\n".to_owned()));
    assert_eq!(st.connect_form.api_key, "sk-pasted-key");
}

fn t17b_temp(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-t17b-state-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir temp");
    dir
}

fn write_template(data_dir: &std::path::Path, name: &str, body: &str) {
    let cmds = data_dir.join("commands");
    std::fs::create_dir_all(&cmds).expect("mkdir commands");
    std::fs::write(cmds.join(format!("{name}.md")), body).expect("write template");
}

#[test]
fn permissions_slash_lists_loaded_lines_read_only() {
    let mut st = TuiState::new();
    st.permission_lines = vec!["[data-dir] shell.run pattern=* -> allow".to_owned()];
    let effects = run_slash(&mut st, "/permissions");
    assert!(effects.is_empty(), "read-only command emits no effect");
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System(
            "[data-dir] shell.run pattern=* -> allow".to_owned()
        ))
    );

    let mut empty = TuiState::new();
    let effects = run_slash(&mut empty, "/permissions");
    assert!(effects.is_empty());
    assert_eq!(
        empty.lines.last(),
        Some(&TranscriptLine::System(
            "no permission rules loaded (read-only)".to_owned()
        ))
    );
}

#[test]
fn user_template_expands_and_submits() {
    let data = t17b_temp("tmpl");
    write_template(&data, "review", "summarize $1: $ARGUMENTS");
    let mut st = TuiState::new();
    st.data_dir = data.to_string_lossy().into_owned();
    st.refresh_user_commands();
    assert_eq!(st.user_commands.len(), 1);

    // Autocomplete offers the template name.
    st.composer = "/rev".to_owned();
    st.cursor = 4;
    let items = st.autocomplete_items();
    assert!(
        items.iter().any(|(cmd, _)| cmd == "/review"),
        "template must join autocomplete: {items:?}"
    );
    st.composer.clear();
    st.cursor = 0;

    let effects = run_slash(&mut st, "/review src/main.rs please");
    assert_eq!(
        effects,
        vec![Effect::SubmitTurn(
            "summarize src/main.rs: src/main.rs please".to_owned()
        )]
    );
    assert!(st.running);
    assert_eq!(
        st.lines.first(),
        Some(&TranscriptLine::User(
            "summarize src/main.rs: src/main.rs please".to_owned()
        ))
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn builtin_name_shadows_user_template() {
    let data = t17b_temp("shadow");
    write_template(&data, "help", "template help that must not win");
    let mut st = TuiState::new();
    st.data_dir = data.to_string_lossy().into_owned();
    let effects = run_slash(&mut st, "/help");
    assert!(effects.is_empty(), "builtin /help emits no submit effect");
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System(super::state::SLASH_HELP.to_owned()))
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn untrusted_workspace_template_is_ignored_by_state() {
    let data = t17b_temp("data");
    let ws = t17b_temp("ws");
    let cmds = ws.join(".primecortex/commands");
    std::fs::create_dir_all(&cmds).expect("mkdir ws commands");
    std::fs::write(cmds.join("local.md"), "run $1").expect("write ws template");
    let mut st = TuiState::new();
    st.data_dir = data.to_string_lossy().into_owned();
    st.cwd = ws.to_string_lossy().into_owned();
    st.refresh_user_commands();
    assert!(
        st.user_commands.is_empty(),
        "untrusted workspace loads nothing"
    );
    let effects = run_slash(&mut st, "/local x");
    assert!(effects.is_empty(), "no submit for an ignored template");
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System(
            "unknown command /local — try /help".to_owned()
        ))
    );
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&ws);
}

/// `TuiState` with an active session and one real checkpoint in a
/// temp cwd; returns `(state, dir, session_id, checkpoint_id)`.
fn undo_fixture() -> (
    TuiState,
    std::path::PathBuf,
    primecortex_types::SessionId,
    String,
) {
    let dir = t17b_temp("undo");
    let session = Session::new_draft("fake", "fake-model", dir.to_string_lossy().into_owned());
    std::fs::write(dir.join("note.txt"), "before\n").expect("seed note");
    let manifest = primecortex_core::CheckpointStore::new(&dir)
        .snapshot(
            &session.id.to_string(),
            "test-tool",
            &["note.txt".to_owned()],
        )
        .expect("snapshot");
    let mut st = TuiState::new();
    st.cwd = dir.to_string_lossy().into_owned();
    st.active_session = Some(session.id);
    (st, dir, session.id, manifest.id)
}

#[test]
fn undo_stage_then_other_key_cancels() {
    let (mut st, dir, _session_id, checkpoint_id) = undo_fixture();
    let effects = run_slash(&mut st, "/undo");
    assert!(effects.is_empty(), "staging emits no effect yet");
    assert_eq!(
        st.pending_undo.as_ref().map(|p| p.checkpoint_id.as_str()),
        Some(checkpoint_id.as_str())
    );
    match st.lines.last() {
        Some(TranscriptLine::System(t)) => {
            assert!(t.contains("press y"), "{t}");
            assert!(t.contains("files only"), "{t}");
            assert!(t.contains(&checkpoint_id), "{t}");
        }
        other => panic!("expected stage system line, got {other:?}"),
    }
    let effects = st.apply_key(Key::Char('x'));
    assert!(effects.is_empty());
    assert!(st.pending_undo.is_none());
    assert!(!st.undo_applied);
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System("undo cancelled".to_owned()))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_redo_cancels_staged_then_confirm_emits_and_redo_reports_applied() {
    let (mut st, dir, session_id, checkpoint_id) = undo_fixture();
    run_slash(&mut st, "/undo");
    assert!(st.pending_undo.is_some());
    // /redo cancels a staged undo before confirmation.
    let effects = run_slash(&mut st, "/redo");
    assert!(effects.is_empty());
    assert!(st.pending_undo.is_none());
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System("staged undo cancelled".to_owned()))
    );

    // Re-stage, confirm with `y` → RestoreCheckpoint effect.
    run_slash(&mut st, "/undo");
    assert!(st.pending_undo.is_some());
    let effects = st.apply_key(Key::Char('y'));
    assert_eq!(
        effects,
        vec![Effect::RestoreCheckpoint {
            session_id,
            checkpoint_id: checkpoint_id.clone(),
        }]
    );
    assert!(st.pending_undo.is_none());
    assert!(st.undo_applied);

    // After confirmation /redo is a no-op line.
    let effects = run_slash(&mut st, "/redo");
    assert!(effects.is_empty());
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System("undo already applied".to_owned()))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_without_checkpoint_and_while_running_are_system_lines() {
    let dir = t17b_temp("undo-none");
    let session = Session::new_draft("fake", "fake-model", dir.to_string_lossy().into_owned());
    let mut st = TuiState::new();
    st.cwd = dir.to_string_lossy().into_owned();
    st.active_session = Some(session.id);
    let effects = run_slash(&mut st, "/undo");
    assert!(effects.is_empty());
    assert!(st.pending_undo.is_none());
    assert_eq!(
        st.lines.last(),
        Some(&TranscriptLine::System(
            "no checkpoints for this session yet".to_owned()
        ))
    );

    // Existing slash guard: refused while a turn runs.
    st.running = true;
    let effects = run_slash(&mut st, "/undo");
    assert!(effects.is_empty());
    assert!(st.pending_undo.is_none());
    match st.lines.last() {
        Some(TranscriptLine::System(t)) => {
            assert!(t.contains("while a turn is running"), "{t}");
        }
        other => panic!("expected running-guard line, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// CLI-6: Esc-cancel keeps the turn `running`+`cancelling` until
/// its TurnDone lands; Enter in between must NOT submit a second
/// turn (which would run on the taken history and clobber state).
/// The typed text survives and submits after the turn finishes.
#[test]
fn esc_cancel_blocks_resubmit_until_turn_done() {
    let mut st = TuiState::new();
    type_str(&mut st, "first");
    let fx = st.apply_key(Key::Enter);
    assert!(matches!(fx.first(), Some(Effect::SubmitTurn(_))), "{fx:?}");
    assert!(st.running);
    let fx = st.apply_key(Key::Esc);
    assert!(fx.iter().any(|e| matches!(e, Effect::CancelTurn)), "{fx:?}");
    assert!(st.running, "cancelled turn is still stopping");
    assert!(st.cancelling);
    type_str(&mut st, "second");
    let fx = st.apply_key(Key::Enter);
    assert!(fx.is_empty(), "submit blocked while cancelling: {fx:?}");
    assert_eq!(st.composer, "second", "typed text is kept");
    st.apply_event(TurnEvent::TurnFinished {
        summary: "[cancelled]".to_owned(),
    });
    assert!(!st.running && !st.cancelling);
    let fx = st.apply_key(Key::Enter);
    assert!(
        matches!(fx.first(), Some(Effect::SubmitTurn(t)) if t == "second"),
        "{fx:?}"
    );
}
