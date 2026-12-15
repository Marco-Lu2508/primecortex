// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Mock-Telegram E2E tests: a real axum server on `127.0.0.1`
//! (ephemeral port) plays the Bot API — scripted `getUpdates`
//! batches, captured `sendMessage` calls — while the gateway under
//! test runs against it with a counting fake driver. No real
//! Telegram, no real model, no public network.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::post;
use primecortex_cli::telegram::{
    GatewayConfig, GatewayState, IncomingMessage, TelegramClient, TurnDriver, handle_message,
    load_offset, run_gateway, store_offset,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

/// Scripted Bot API mock: FIFO `getUpdates` responses + captured sends.
#[derive(Default)]
struct MockState {
    batches: Mutex<VecDeque<Vec<serde_json::Value>>>,
    sent: Mutex<Vec<serde_json::Value>>,
    get_updates_calls: std::sync::atomic::AtomicUsize,
}

impl MockState {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn push_batch(&self, updates: Vec<serde_json::Value>) {
        self.batches.lock().expect("batches").push_back(updates);
    }

    fn sent(&self) -> Vec<serde_json::Value> {
        self.sent.lock().expect("sent").clone()
    }
}

fn msg_update(update_id: i64, chat_id: i64, text: &str) -> serde_json::Value {
    serde_json::json!({
        "update_id": update_id,
        "message": {
            "message_id": update_id,
            "from": {"id": 42, "is_bot": false, "first_name": "Test"},
            "chat": {"id": chat_id, "type": "private"},
            "date": 1_700_000_000,
            "text": text,
        }
    })
}

async fn get_updates_handler(
    State(state): State<Arc<MockState>>,
    Json(_body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    state
        .get_updates_calls
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let batch = state
        .batches
        .lock()
        .expect("batches")
        .pop_front()
        .unwrap_or_default();
    Json(serde_json::json!({ "ok": true, "result": batch }))
}

async fn send_message_handler(
    State(state): State<Arc<MockState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    state.sent.lock().expect("sent").push(body);
    Json(serde_json::json!({ "ok": true, "result": { "message_id": 1 } }))
}

async fn serve_mock(state: Arc<MockState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    // Route shape mirrors the real API: /bot<token>/<method>.
    // Handlers don't read the `{token}` capture (State only).
    let app = Router::new()
        .route("/bot{token}/getUpdates", post(get_updates_handler))
        .route("/bot{token}/sendMessage", post(send_message_handler))
        .with_state(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

/// Counting driver: records prompts per chat, replies with a fixed
/// text (or an echo), and records `/new` resets.
#[derive(Default)]
struct RecordingDriver {
    prompts: Mutex<Vec<(i64, String)>>,
    resets: Mutex<Vec<i64>>,
    reply: String,
}

impl RecordingDriver {
    fn new(reply: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.into(),
            ..Self::default()
        })
    }

    fn prompts(&self) -> Vec<(i64, String)> {
        self.prompts.lock().expect("prompts").clone()
    }

    fn reset_count(&self) -> usize {
        self.resets.lock().expect("resets").len()
    }
}

#[async_trait::async_trait]
impl TurnDriver for RecordingDriver {
    async fn run_turn(&self, chat_id: i64, prompt: &str) -> Result<String, String> {
        self.prompts
            .lock()
            .expect("prompts")
            .push((chat_id, prompt.to_owned()));
        Ok(self.reply.clone())
    }

    async fn reset_session(&self, chat_id: i64) {
        self.resets.lock().expect("resets").push(chat_id);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("pc-telegram-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn msg(update_id: i64, chat_id: i64, text: &str) -> IncomingMessage {
    IncomingMessage {
        update_id,
        chat_id,
        from_id: Some(42),
        text: text.to_owned(),
    }
}

#[tokio::test]
async fn allowed_message_runs_turn_and_sends_reply() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![123], temp_dir("allowed"));
    let driver = RecordingDriver::new("hello from fake");
    let mut state = GatewayState::default();

    let handled = handle_message(
        &msg(1, 123, "ping"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;

    assert!(
        matches!(handled, primecortex_cli::telegram::Handled::Turn { .. }),
        "{handled:?}"
    );
    assert_eq!(driver.prompts(), vec![(123, "ping".to_owned())]);
    let sent = mock.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["chat_id"], serde_json::json!(123));
    assert_eq!(sent[0]["text"], serde_json::json!("hello from fake"));
    handle.abort();
}

#[tokio::test]
async fn unauthorized_chat_never_starts_a_turn() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![123], temp_dir("unauth"));
    let driver = RecordingDriver::new("must never be sent");
    let mut state = GatewayState::default();

    let handled = handle_message(
        &msg(1, 999, "do something"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;

    assert!(
        matches!(handled, primecortex_cli::telegram::Handled::Unauthorized),
        "{handled:?}"
    );
    assert!(
        driver.prompts().is_empty(),
        "no turn may start: {:?}",
        driver.prompts()
    );
    // WEB-15: unauthorized chats are dropped silently — no reply at
    // all (strangers must not burn send quota or learn the bot lives).
    assert!(
        mock.sent().is_empty(),
        "unauthorized message must not trigger a reply: {:?}",
        mock.sent()
    );
    handle.abort();
}

#[tokio::test]
async fn long_reply_is_chunked_to_telegram_limit() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![123], temp_dir("chunk"));
    let long = "word ".repeat(2000); // 10_000 chars > 4096
    let driver = RecordingDriver::new(long.clone());
    let mut state = GatewayState::default();

    let _ = handle_message(
        &msg(1, 123, "long please"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;

    let sent = mock.sent();
    assert!(
        sent.len() > 1,
        "expected multiple chunks, got {}",
        sent.len()
    );
    let mut joined = String::new();
    for s in &sent {
        let text = s["text"].as_str().expect("text");
        assert!(
            text.chars().count() <= 4096,
            "chunk too long: {}",
            text.chars().count()
        );
        joined.push_str(text);
        joined.push(' ');
    }
    assert!(
        joined.contains("word"),
        "reply content must survive chunking"
    );
    handle.abort();
}

#[tokio::test]
async fn new_command_resets_session_without_a_turn() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![123], temp_dir("new"));
    let driver = RecordingDriver::new("reply");
    let mut state = GatewayState::default();
    // Pretend a prior turn left history for this chat.
    state
        .history_mut(123)
        .push(primecortex_types::Message::user("earlier"));
    assert!(state.has_history(123));

    let handled = handle_message(
        &msg(2, 123, "/new"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;

    assert!(
        matches!(handled, primecortex_cli::telegram::Handled::NewSession),
        "{handled:?}"
    );
    assert!(!state.has_history(123), "/new must drop the chat history");
    assert_eq!(driver.reset_count(), 1);
    assert!(driver.prompts().is_empty(), "/new must not run a turn");
    let sent = mock.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]["text"]
            .as_str()
            .expect("text")
            .contains("New session"),
        "{sent:?}"
    );

    // Next ordinary message starts a fresh turn (new session slot).
    let _ = handle_message(
        &msg(3, 123, "fresh start"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;
    assert_eq!(driver.prompts(), vec![(123, "fresh start".to_owned())]);
    handle.abort();
}

#[tokio::test]
async fn help_and_start_answer_without_a_turn_and_mentions_strip() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![123], temp_dir("help"));
    let driver = RecordingDriver::new("reply");
    let mut state = GatewayState::default();

    for (id, text) in [(1, "/start"), (2, "/help"), (3, "@primecortex_bot /help")] {
        let handled = handle_message(
            &msg(id, 123, text),
            &cfg,
            &client,
            &(driver.clone() as Arc<dyn TurnDriver>),
            &mut state,
        )
        .await;
        assert!(
            matches!(handled, primecortex_cli::telegram::Handled::Help),
            "{text}: {handled:?}"
        );
    }
    assert!(driver.prompts().is_empty(), "help must not run a turn");
    let sent = mock.sent();
    assert_eq!(sent.len(), 3);
    for s in &sent {
        assert!(s["text"].as_str().expect("text").contains("/new"), "{s:?}");
    }

    // Group mention on ordinary text: stripped before the turn.
    let _ = handle_message(
        &msg(4, 123, "@primecortex_bot do the thing"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;
    assert_eq!(driver.prompts(), vec![(123, "do the thing".to_owned())]);
    handle.abort();
}

#[tokio::test]
async fn poll_loop_persists_offset_and_processes_batches() {
    let dir = temp_dir("loop");
    let mock = MockState::new();
    mock.push_batch(vec![
        msg_update(10, 123, "first"),
        msg_update(11, 999, "stranger"),
        msg_update(12, 123, "second"),
    ]);
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let mut cfg = GatewayConfig::new(vec![123], dir.clone());
    cfg.max_polls = 2; // batch poll + one empty poll, then stop
    cfg.idle_pause = Duration::from_millis(1);
    let driver = RecordingDriver::new("ack");

    run_gateway(cfg, client, driver.clone() as Arc<dyn TurnDriver>)
        .await
        .expect("gateway loop");

    // Two allowed turns, stranger ignored (no turn for 999).
    assert_eq!(
        driver.prompts(),
        vec![(123, "first".to_owned()), (123, "second".to_owned())]
    );
    // Offset persisted past the last update (12 + 1).
    let offset = load_offset(&dir.join("telegram-offset")).expect("offset persisted");
    assert_eq!(offset, 13);

    // A fresh gateway over the same dir resumes from the offset file:
    // the persisted value is exactly what the next poll would send.
    let path = dir.join("telegram-offset");
    assert_eq!(load_offset(&path), Some(13));
    let _ = store_offset(&path, 13);
    assert_eq!(load_offset(&path), Some(13));
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

fn msg_from(update_id: i64, chat_id: i64, from_id: i64, text: &str) -> IncomingMessage {
    IncomingMessage {
        update_id,
        chat_id,
        from_id: Some(from_id),
        text: text.to_owned(),
    }
}

/// WEB-3: an allowlisted GROUP chat without a user allowlist must
/// not authorize every group member — the message is refused and
/// no turn runs.
#[tokio::test]
async fn group_chat_without_user_allowlist_is_refused() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let cfg = GatewayConfig::new(vec![-100123], temp_dir("group-no-users"));
    let driver = RecordingDriver::new("must never run");
    let mut state = GatewayState::default();

    let handled = handle_message(
        &msg_from(1, -100123, 999, "@primecortex_bot summarize the workspace"),
        &cfg,
        &client,
        &(driver.clone() as Arc<dyn TurnDriver>),
        &mut state,
    )
    .await;
    assert!(
        matches!(handled, primecortex_cli::telegram::Handled::Unauthorized),
        "{handled:?}"
    );
    assert!(
        driver.prompts().is_empty(),
        "group member must not drive the agent"
    );
    assert!(mock.sent().is_empty(), "refusal is silent (WEB-15)");
    handle.abort();
}

/// WEB-3: with a user allowlist, a listed group member runs turns
/// (per-user session) while an unlisted member is refused.
#[tokio::test]
async fn group_user_allowlist_gates_senders() {
    let mock = MockState::new();
    let (base, handle) = serve_mock(Arc::clone(&mock)).await;
    let client = TelegramClient::new(base, "test-token");
    let mut cfg = GatewayConfig::new(vec![-100123], temp_dir("group-users"));
    cfg.user_allowlist = vec![42];
    let driver = RecordingDriver::new("group reply");
    let mut state = GatewayState::default();
    let drv = driver.clone() as Arc<dyn TurnDriver>;

    let stranger = handle_message(
        &msg_from(1, -100123, 999, "@primecortex_bot do things"),
        &cfg,
        &client,
        &drv,
        &mut state,
    )
    .await;
    assert!(
        matches!(stranger, primecortex_cli::telegram::Handled::Unauthorized),
        "{stranger:?}"
    );
    assert!(driver.prompts().is_empty());

    let member = handle_message(
        &msg_from(2, -100123, 42, "@primecortex_bot do things"),
        &cfg,
        &client,
        &drv,
        &mut state,
    )
    .await;
    assert!(
        matches!(member, primecortex_cli::telegram::Handled::Turn { .. }),
        "{member:?}"
    );
    assert_eq!(driver.prompts(), vec![(-100123, "do things".to_owned())]);
    handle.abort();
}
