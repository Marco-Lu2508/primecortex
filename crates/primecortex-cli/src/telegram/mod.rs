//! `primecortex telegram` — a real Telegram bot gateway over the
//! Bot API: long-polling `getUpdates`, a strict numeric chat-id
//! allowlist, one agent turn per allowed text message, chunked
//! `sendMessage` replies.
//!
//! Honest scope (no fake surface):
//! - **Long-polling only.** No webhook, no public server, no cloud:
//!   the process polls outbound and needs no inbound port.
//! - **Allowlist is mandatory.** Without
//!   `PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS` the gateway refuses to
//!   start (exit ≠ 0); messages from other chats never start a turn.
//! - **Token only from the environment**
//!   (`PRIMECORTEX_TELEGRAM_BOT_TOKEN`) — never a CLI argument,
//!   never a file, never logged.
//! - Plain text only: no inline keyboards/buttons, no payments, no
//!   media handling. Non-text updates are skipped (offset advances).
//! - Gated tools keep the CLI approval policy (`--approve-all` /
//!   `--deny-gated` / headless deny); there is no interactive
//!   approval round-trip over Telegram.
//!
//! Commands in chat: `/start` + `/help` (help text), `/new` (fresh
//! session for that chat). `@botname` mentions in groups are
//! stripped before classification.
//!
//! Modules: [`types`] (pure parsing/chunking/allowlist/offset),
//! [`client`] (Bot API HTTP + backoff), [`gateway`] (poll loop +
//! per-chat sessions). The binary wires the real agent through
//! `build_agent` exactly like `run`/`repl`.

pub mod buttons;
pub mod client;
pub mod gateway;
pub mod types;

pub use buttons::{
    CallbackAction, CallbackQuery, InlineButton, parse_callback_action, parse_callback_queries,
};

pub use client::{ApiError, TelegramClient, backoff_for, is_retryable};
pub use gateway::{
    AgentDriver, GatewayConfig, GatewayState, Handled, SentMessage, TurnDriver, handle_message,
    run_gateway,
};
pub use types::{
    ALLOWED_CHAT_IDS_ENV, ALLOWED_USER_IDS_ENV, API_BASE_ENV, BOT_TOKEN_ENV, Command, HELP_TEXT,
    IncomingMessage, MAX_MESSAGE_CHARS, NOT_AUTHORIZED_TEXT, OFFSET_FILE_NAME, api_base_from_env,
    bot_token_from_env, chunk_for_telegram, chunk_text, classify, classify_message, is_allowed,
    load_offset, parse_allowlist, parse_updates, parse_user_allowlist, store_offset,
    strip_bot_mention, user_allowed,
};
