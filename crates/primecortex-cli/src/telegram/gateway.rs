//! Gateway loop: long-poll `getUpdates`, gate every message through
//! the chat-id allowlist, run each allowed text as exactly one agent
//! turn through the [`TurnDriver`] seam, and answer chunked via
//! `sendMessage`.
//!
//! Production wires the real [`primecortex_core::Agent`] (built in
//! the binary exactly like `run`/`repl`); tests wire a counting fake
//! driver plus the loopback mock Telegram server.

use super::client::{TelegramClient, backoff_for, is_retryable};
use super::types::{
    Command, HELP_TEXT, IncomingMessage, NOT_AUTHORIZED_TEXT, OFFSET_FILE_NAME, chunk_for_telegram,
    classify_message, is_allowed, load_offset, store_offset,
};
use crate::gateways::GatewayLimits;
use primecortex_types::{Message, Session};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Runs one agent turn for a chat and returns the assistant text.
/// One call = one turn; the gateway never calls it for ignored,
/// unauthorized or command messages.
#[async_trait::async_trait]
pub trait TurnDriver: Send + Sync {
    /// Run `prompt` in the chat's session; returns the reply text
    /// (may be empty for a tools-only turn — the gateway answers
    /// with an honest placeholder then).
    async fn run_turn(&self, chat_id: i64, prompt: &str) -> Result<String, String>;

    /// Drop the chat's session/history (`/new`). Production rebuilds
    /// the agent against a fresh session on the next turn.
    async fn reset_session(&self, chat_id: i64);
}

/// Static gateway configuration (token-free: the client owns it).
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Numeric chat ids allowed to run turns.
    pub allowlist: Vec<i64>,
    /// Data dir holding the offset file (and, in production, the
    /// session store).
    pub data_dir: PathBuf,
    /// Long-poll timeout we ask Telegram for, in seconds.
    pub poll_timeout_secs: i64,
    /// Pause between two polls when Telegram returns no updates
    /// immediately (tests: `0`).
    pub idle_pause: Duration,
    /// Maximum poll rounds (`u64::MAX` = run until Ctrl-C in tests
    /// that abort the task instead).
    pub max_polls: u64,
    /// Per-sender rate + global concurrency limits.
    pub limits: GatewayLimits,
    /// Per-chat retained history cap in messages (0 = unbounded;
    /// production defaults to a bounded cap).
    pub max_history_messages: usize,
}

impl GatewayConfig {
    /// Sensible production defaults around allowlist + data dir.
    #[must_use]
    pub fn new(allowlist: Vec<i64>, data_dir: PathBuf) -> Self {
        Self {
            allowlist,
            data_dir,
            poll_timeout_secs: super::types::POLL_TIMEOUT_SECS,
            idle_pause: Duration::from_millis(200),
            max_polls: u64::MAX,
            limits: GatewayLimits::new(),
            max_history_messages: crate::gateways::DEFAULT_MAX_HISTORY_MESSAGES,
        }
    }

    /// Offset persistence path (`<data-dir>/telegram-offset`).
    #[must_use]
    pub fn offset_path(&self) -> PathBuf {
        self.data_dir.join(OFFSET_FILE_NAME)
    }
}

/// Per-chat conversation state kept by the gateway loop: the agent
/// history handed to the driver on every turn.
#[derive(Debug, Default)]
pub struct GatewayState {
    histories: HashMap<i64, Vec<Message>>,
}

impl GatewayState {
    /// History for `chat_id` (created empty on first use).
    #[must_use]
    pub fn history_mut(&mut self, chat_id: i64) -> &mut Vec<Message> {
        self.histories.entry(chat_id).or_default()
    }

    /// Trim one chat's history to `max_messages` (0 = unbounded),
    /// dropping the oldest messages from the front.
    pub fn trim_history(&mut self, chat_id: i64, max_messages: usize) {
        if max_messages == 0 {
            return;
        }
        if let Some(history) = self.histories.get_mut(&chat_id)
            && history.len() > max_messages
        {
            let drop = history.len() - max_messages;
            history.drain(..drop);
        }
    }

    /// Drop one chat's history (`/new`); other chats keep theirs.
    pub fn reset(&mut self, chat_id: i64) {
        self.histories.remove(&chat_id);
    }

    /// Whether a history exists for `chat_id` (test observability).
    #[must_use]
    pub fn has_history(&self, chat_id: i64) -> bool {
        self.histories.contains_key(&chat_id)
    }
}

/// Outcome of handling one incoming message (test observability +
/// honest logging). The gateway acts on it; tests assert on it.
#[derive(Debug, Clone, PartialEq)]
pub enum Handled {
    /// Message had no usable text: offset advanced, nothing sent.
    Ignored,
    /// Chat not on the allowlist: at most the short refusal was sent,
    /// **no turn was started**.
    Unauthorized,
    /// `/help` or `/start`: help text sent, no turn.
    Help,
    /// `/new`: the chat's session was reset, confirmation sent.
    NewSession,
    /// One agent turn ran; the reply was sent (chunked).
    Turn {
        /// Reply text returned by the driver.
        text: String,
    },
    /// A turn (or a send) failed; an honest error note was attempted.
    Failed {
        /// Human-readable error (never credentials).
        message: String,
    },
}

/// Handle one incoming message end-to-end. Extracted from the poll
/// loop so tests can drive it directly (and the loop stays thin).
pub async fn handle_message(
    msg: &IncomingMessage,
    cfg: &GatewayConfig,
    client: &TelegramClient,
    driver: &Arc<dyn TurnDriver>,
    state: &mut GatewayState,
) -> Handled {
    if !is_allowed(&cfg.allowlist, msg.chat_id) {
        // No turn, ever. One short refusal is the most we ever send.
        let _ = client.send_message(msg.chat_id, NOT_AUTHORIZED_TEXT).await;
        return Handled::Unauthorized;
    }
    match classify_message(&msg.text) {
        Command::Ignore => Handled::Ignored,
        Command::Help => {
            send_text(client, msg.chat_id, HELP_TEXT).await;
            Handled::Help
        }
        Command::New => {
            state.reset(msg.chat_id);
            driver.reset_session(msg.chat_id).await;
            send_text(client, msg.chat_id, "New session started.").await;
            Handled::NewSession
        }
        Command::Turn(prompt) => {
            state.trim_history(msg.chat_id, cfg.max_history_messages);
            let Some(_permit) = cfg.limits.try_admit(&msg.chat_id.to_string()).await else {
                send_text(client, msg.chat_id, "rate limited — try again shortly.").await;
                return Handled::Failed {
                    message: "rate limited".to_owned(),
                };
            };
            match driver.run_turn(msg.chat_id, &prompt).await {
                Ok(text) => {
                    let reply = if text.trim().is_empty() {
                        "(the turn produced no text)".to_owned()
                    } else {
                        text
                    };
                    send_text(client, msg.chat_id, &reply).await;
                    Handled::Turn { text: reply }
                }
                Err(e) => {
                    send_text(client, msg.chat_id, &format!("error running turn: {e}")).await;
                    Handled::Failed { message: e }
                }
            }
        }
    }
}

/// Send `text` chunked to the 4096-char Telegram limit. Best effort:
/// a failed send is logged by the caller via the returned count.
async fn send_text(client: &TelegramClient, chat_id: i64, text: &str) -> usize {
    let mut sent = 0;
    for chunk in chunk_for_telegram(text) {
        if client.send_message(chat_id, &chunk).await.is_ok() {
            sent += 1;
        } else {
            eprintln!("telegram: sendMessage to chat {chat_id} failed");
            break;
        }
    }
    sent
}

/// Run the long-poll loop until Ctrl-C (SIGINT) or `max_polls`
/// rounds elapsed. Network errors, 429 and 5xx back off and retry —
/// the loop never crashes on a transient failure. The offset is
/// persisted after every processed update, so a restart resumes
/// exactly after the last handled message.
pub async fn run_gateway(
    cfg: GatewayConfig,
    client: TelegramClient,
    driver: Arc<dyn TurnDriver>,
) -> anyhow::Result<()> {
    let offset_path = cfg.offset_path();
    if let Some(parent) = offset_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
    }
    let mut offset: Option<i64> = load_offset(&offset_path);
    let mut state = GatewayState::default();
    let mut polls: u64 = 0;
    let mut failures: u32 = 0;

    eprintln!(
        "primecortex telegram: allowlist {} chat(s), data-dir {} (Ctrl-C to stop)",
        cfg.allowlist.len(),
        cfg.data_dir.display()
    );

    loop {
        if polls >= cfg.max_polls {
            eprintln!("primecortex telegram: poll budget exhausted, stopping");
            return Ok(());
        }
        polls += 1;

        // Ctrl-C ends the loop between polls; an in-flight poll or
        // turn is allowed to finish first (offset already persisted
        // per update, so nothing is replayed or lost).
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                eprintln!("primecortex telegram: stopping (signal received)");
                return Ok(());
            }
            result = client.get_updates(offset) => {
                match result {
                    Ok(updates) => {
                        failures = 0;
                        if updates.is_empty() {
                            if !cfg.idle_pause.is_zero() {
                                tokio::time::sleep(cfg.idle_pause).await;
                            }
                            continue;
                        }
                        for msg in &updates {
                            let handled = handle_message(msg, &cfg, &client, &driver, &mut state).await;
                            if !matches!(handled, Handled::Turn { .. } | Handled::Help | Handled::NewSession | Handled::Ignored | Handled::Unauthorized) {
                                eprintln!("telegram: chat {} -> {handled:?}", msg.chat_id);
                            }
                            // Advance + persist past THIS update before
                            // the next one, so a crash mid-batch never
                            // replays a finished turn.
                            offset = Some(msg.update_id.saturating_add(1));
                            if let Err(e) = store_offset(&offset_path, offset.unwrap_or(0)) {
                                eprintln!("telegram: persist offset failed: {e}");
                            }
                        }
                    }
                    Err(err) => {
                        let wait = backoff_for(failures, if is_retryable(&err) { Some(&err) } else { None });
                        failures = failures.saturating_add(1);
                        eprintln!("telegram: getUpdates failed ({err}); retrying in {}s", wait.as_secs());
                        tokio::select! {
                            biased;
                            _ = tokio::signal::ctrl_c() => {
                                eprintln!("primecortex telegram: stopping (signal received)");
                                return Ok(());
                            }
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                }
            }
        }
    }
}

/// Production [`TurnDriver`] over a real [`primecortex_core::Agent`]:
/// one agent per chat session, rebuilt from the binary's central
/// `build_agent` closure on `/new` (the binary owns flags/store/
/// approver wiring; this type owns the per-chat agent + history).
///
/// `build` is called with the chat's current [`Session`] and must
/// return an agent whose sink persists into the same store (the
/// binary's `build_agent` does exactly that, like `run`/`repl`).
pub struct AgentDriver {
    build: Box<dyn Fn(Session) -> primecortex_core::Agent + Send + Sync>,
    new_session: Box<dyn Fn() -> Session + Send + Sync>,
    cwd: String,
    chats: Mutex<HashMap<i64, ChatSlot>>,
    max_history_messages: usize,
}

struct ChatSlot {
    session: Session,
    agent: primecortex_core::Agent,
    history: Vec<Message>,
}

impl AgentDriver {
    /// Build a driver from the binary's agent factory + fresh-session
    /// factory (`Session::new_draft` over provider slug/model/cwd).
    #[must_use]
    pub fn new(
        build: impl Fn(Session) -> primecortex_core::Agent + Send + Sync + 'static,
        new_session: impl Fn() -> Session + Send + Sync + 'static,
        cwd: impl Into<String>,
    ) -> Self {
        Self::with_limits(
            build,
            new_session,
            cwd,
            crate::gateways::DEFAULT_MAX_HISTORY_MESSAGES,
        )
    }

    /// Build a driver with an explicit per-chat history cap.
    #[must_use]
    pub fn with_limits(
        build: impl Fn(Session) -> primecortex_core::Agent + Send + Sync + 'static,
        new_session: impl Fn() -> Session + Send + Sync + 'static,
        cwd: impl Into<String>,
        max_history_messages: usize,
    ) -> Self {
        Self {
            build: Box::new(build),
            new_session: Box::new(new_session),
            cwd: cwd.into(),
            chats: Mutex::new(HashMap::new()),
            max_history_messages,
        }
    }
}

#[async_trait::async_trait]
impl TurnDriver for AgentDriver {
    async fn run_turn(&self, chat_id: i64, prompt: &str) -> Result<String, String> {
        let mut chats = self.chats.lock().await;
        let slot = match chats.get_mut(&chat_id) {
            Some(slot) => slot,
            None => {
                let session = (self.new_session)();
                let agent = (self.build)(session.clone());
                chats.insert(
                    chat_id,
                    ChatSlot {
                        session,
                        agent,
                        history: Vec::new(),
                    },
                );
                chats.get_mut(&chat_id).expect("just inserted")
            }
        };
        let ctx = primecortex_tools::ToolContext {
            cwd: self.cwd.clone(),
            session_id: slot.session.id.to_string(),
        };
        match slot
            .agent
            .run_turn(&mut slot.history, prompt.to_owned(), &ctx)
            .await
        {
            Ok(out) => {
                if self.max_history_messages > 0 && slot.history.len() > self.max_history_messages {
                    let drop = slot.history.len() - self.max_history_messages;
                    slot.history.drain(..drop);
                }
                Ok(out.text)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    async fn reset_session(&self, chat_id: i64) {
        // Drop the slot: the next turn builds a fresh session/agent
        // (and the old session row stays persisted in the store,
        // exactly like repl's `/new` semantics).
        self.chats.lock().await.remove(&chat_id);
    }
}

/// Serializable record of one sent message (mock-server capture in
/// tests; kept here so the shape lives next to the gateway).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SentMessage {
    /// Recipient chat id.
    pub chat_id: i64,
    /// Message text (one chunk).
    pub text: String,
}
