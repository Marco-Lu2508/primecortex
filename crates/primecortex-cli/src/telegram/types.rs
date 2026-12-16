//! Pure helpers for the Telegram gateway: env allowlist parsing,
//! update parsing, bot-mention stripping, command detection and
//! message chunking. No network, no secrets, fully unit-testable.

use serde::Deserialize;

/// Env var with the comma-separated numeric chat-id allowlist.
pub const ALLOWED_CHAT_IDS_ENV: &str = "PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS";
/// Env var with the optional comma-separated numeric user-id
/// allowlist (WEB-3). When set, every message's sender (`from_id`)
/// must be listed — in addition to the chat allowlist. When unset,
/// only private (1:1) chats are authorized by chat id alone;
/// group/channel chats are refused.
pub const ALLOWED_USER_IDS_ENV: &str = "PRIMECORTEX_TELEGRAM_ALLOWED_USER_IDS";
/// Env var with the bot token (never a CLI arg, file or log line).
pub const BOT_TOKEN_ENV: &str = "PRIMECORTEX_TELEGRAM_BOT_TOKEN";
/// Env var with the Telegram Bot API base URL.
pub const API_BASE_ENV: &str = "PRIMECORTEX_TELEGRAM_API_BASE";
/// Default Bot API base.
pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";
/// File name (inside the data dir) holding the next `getUpdates` offset.
pub const OFFSET_FILE_NAME: &str = "telegram-offset";
/// Telegram hard limit for one `sendMessage` text, in characters.
pub const MAX_MESSAGE_CHARS: usize = 4096;
/// Long-poll timeout sent to Telegram, in seconds.
pub const POLL_TIMEOUT_SECS: i64 = 25;

/// Help text answered for `/start` and `/help`.
pub const HELP_TEXT: &str = "PrimeCortex on Telegram\n\
\n\
Commands:\n\
/start, /help — show this help\n\
/new — start a new session (forget this chat's history)\n\
\n\
Any other text runs as one agent turn in this chat's session.\n\
Only allowlisted chats can use the bot; there is no webhook and no \
inline-button flow (plain long-polling).";

/// Short refusal sent to non-allowlisted chats (no turn is started).
pub const NOT_AUTHORIZED_TEXT: &str = "not authorized";

/// Parse the allowlist from its raw env value.
///
/// Returns an error naming the variable when the value is empty or any
/// entry is not a numeric chat id. There is deliberately no
/// open-mode: an empty allowlist must never start the gateway. The
/// `*` wildcard is rejected here too — Telegram has no any-sender
/// mode (use `--allow-any-sender` only on the HTTP gateways).
pub fn parse_allowlist(raw: Option<&str>) -> Result<Vec<i64>, String> {
    let Some(raw) = raw else {
        return Err(format!(
            "{ALLOWED_CHAT_IDS_ENV} is not set — refusing to start\n\
             (set it to a comma-separated list of numeric chat ids; there is no open mode)"
        ));
    };
    if raw.trim() == "*" || raw.split(',').any(|p| p.trim() == "*") {
        return Err(format!(
            "{ALLOWED_CHAT_IDS_ENV}: '*' rejected — Telegram requires explicit numeric chat ids (no any-sender mode)"
        ));
    }
    let ids: Vec<i64> = parse_allowlist_entries(raw)?;
    if ids.is_empty() {
        return Err(format!(
            "{ALLOWED_CHAT_IDS_ENV} is empty — refusing to start\n\
             (set it to a comma-separated list of numeric chat ids; there is no open mode)"
        ));
    }
    Ok(ids)
}

/// Parse allowlist entries, rejecting any non-numeric entry loudly.
pub fn parse_allowlist_entries(raw: &str) -> Result<Vec<i64>, String> {
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        let id: i64 = entry
            .parse()
            .map_err(|_| format!("{ALLOWED_CHAT_IDS_ENV}: {entry:?} is not a numeric chat id"))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Whether `chat_id` is on the allowlist.
#[must_use]
pub fn is_allowed(allowlist: &[i64], chat_id: i64) -> bool {
    allowlist.contains(&chat_id)
}

/// Parse the optional user-id allowlist from its raw env value.
/// Unset/empty means "no user allowlist" (see [`user_allowed`]);
/// a `*` entry or a non-numeric entry is an error naming the
/// variable (there is no any-sender mode for Telegram users).
pub fn parse_user_allowlist(raw: Option<&str>) -> Result<Vec<i64>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    if raw.split(',').any(|p| p.trim() == "*") {
        return Err(format!(
            "{ALLOWED_USER_IDS_ENV}: '*' rejected — Telegram requires explicit numeric user ids (no any-sender mode)"
        ));
    }
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        let id: i64 = entry
            .parse()
            .map_err(|_| format!("{ALLOWED_USER_IDS_ENV}: {entry:?} is not a numeric user id"))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// User-level authorization for one message (WEB-3), in addition
/// to the chat allowlist check:
///
/// - user allowlist set: `from_id` must be listed (a missing
///   sender id is refused);
/// - user allowlist empty: private chats (positive chat id — the
///   chat id IS the user's) keep chat-id authorization, while
///   group/channel chats (negative chat id) are refused: a chat
///   entry there would otherwise authorize every group member.
#[must_use]
pub fn user_allowed(user_allowlist: &[i64], chat_id: i64, from_id: Option<i64>) -> bool {
    if !user_allowlist.is_empty() {
        return from_id.is_some_and(|id| user_allowlist.contains(&id));
    }
    chat_id > 0
}

/// Read the bot token from the environment. The token is never
/// accepted as a CLI argument, never read from a file and never
/// logged (this fn only reports *that* it is missing).
pub fn bot_token_from_env() -> Result<String, String> {
    match std::env::var(BOT_TOKEN_ENV) {
        Ok(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(format!(
            "{BOT_TOKEN_ENV} is not set — refusing to start\n\
             (set the bot token in the environment; it is never a CLI argument, file or log line)"
        )),
    }
}

/// Bot API base URL from env (default [`DEFAULT_API_BASE`]), with any
/// trailing slash trimmed so URL joins stay exact.
#[must_use]
pub fn api_base_from_env() -> String {
    match std::env::var(API_BASE_ENV) {
        Ok(v) if !v.trim().is_empty() => v.trim_end_matches('/').to_owned(),
        _ => DEFAULT_API_BASE.to_owned(),
    }
}

/// One parsed `message` update from `getUpdates`.
#[derive(Debug, Clone, PartialEq)]
pub struct IncomingMessage {
    /// Telegram update id.
    pub update_id: i64,
    /// Chat the message belongs to.
    pub chat_id: i64,
    /// Sender user id when Telegram reports one.
    pub from_id: Option<i64>,
    /// Message text (`""` for non-text updates).
    pub text: String,
}

/// `getUpdates` wire shape (only the fields the gateway reads).
#[derive(Debug, Clone, Deserialize)]
struct UpdatesResponse {
    result: Vec<RawUpdate>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<RawMessage>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawMessage {
    chat: RawChat,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    from: Option<RawUser>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawChat {
    id: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct RawUser {
    id: i64,
}

/// Parse a `getUpdates` JSON body into incoming messages.
///
/// Updates without a `message` (or without text) are kept with empty
/// text so the caller still advances the offset past them; only
/// message-shaped updates appear here at all.
pub fn parse_updates(body: &str) -> Result<Vec<IncomingMessage>, String> {
    let doc: UpdatesResponse =
        serde_json::from_str(body).map_err(|e| format!("parse getUpdates response: {e}"))?;
    Ok(parse_raw_updates(&doc.result))
}

/// Map raw wire updates to [`IncomingMessage`]s (message-shaped only).
fn parse_raw_updates(raw: &[RawUpdate]) -> Vec<IncomingMessage> {
    raw.iter()
        .filter_map(|u| {
            let message = u.message.as_ref()?;
            Some(IncomingMessage {
                update_id: u.update_id,
                chat_id: message.chat.id,
                from_id: message.from.as_ref().map(|f| f.id),
                text: message.text.clone().unwrap_or_default(),
            })
        })
        .collect()
}

/// Strip a leading `@botname` mention (group chats) and surrounding
/// whitespace. Only a mention at the very start is removed, matching
/// how Telegram clients address the bot in groups.
#[must_use]
pub fn strip_bot_mention(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        // Mention token: up to the first whitespace.
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        // SAFETY-UTF8: `end` is a boundary in `rest` per `find` (or length).
        #[allow(clippy::string_slice)]
        let mention = &rest[..end];
        if !mention.is_empty()
            && mention
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            // SAFETY-UTF8: as above.
            #[allow(clippy::string_slice)]
            let tail = &rest[end..];
            return tail.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

/// What a cleaned message text asks the gateway to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `/start` or `/help` — answer with [`HELP_TEXT`], no turn.
    Help,
    /// `/new` — drop this chat's session/history, no turn.
    New,
    /// Ordinary text — run one agent turn with this prompt.
    Turn(String),
    /// Empty after cleaning (mention-only, whitespace) — ignore.
    Ignore,
}

/// Classify cleaned text (mention already stripped) into a [`Command`].
/// A trailing `@botname` on the command word (`/help@mybot`) is also
/// tolerated, as Telegram sends it in groups.
#[must_use]
pub fn classify(text: &str) -> Command {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Command::Ignore;
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let word = first.split('@').next().unwrap_or(first);
    match word {
        "/start" | "/help" => Command::Help,
        "/new" => Command::New,
        _ => Command::Turn(trimmed.to_owned()),
    }
}

/// Clean (strip mention) then classify — the one entry point the
/// gateway loop uses per message.
#[must_use]
pub fn classify_message(text: &str) -> Command {
    classify(&strip_bot_mention(text))
}

/// Split `text` into chunks of at most `max_chars` characters
/// (Telegram counts characters, not bytes), preferring to break on
/// whitespace just before the limit so words stay intact. A single
/// token longer than the limit is hard-split on char boundaries.
#[must_use]
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let char_count = rest.chars().count();
        if char_count <= max_chars {
            if !rest.is_empty() {
                chunks.push(rest.to_owned());
            }
            break;
        }
        // Byte index of the char at position max_chars (the first
        // char that would overflow).
        let limit_byte = rest
            .char_indices()
            .nth(max_chars)
            .map_or(rest.len(), |(i, _)| i);
        // SAFETY-UTF8: `limit_byte` comes from `char_indices` on `rest`.
        #[allow(clippy::string_slice)]
        let window = &rest[..limit_byte];
        match window.rfind(char::is_whitespace) {
            Some(pos) if pos > 0 => {
                // SAFETY-UTF8: `pos` is a boundary in `rest` per `rfind`.
                #[allow(clippy::string_slice)]
                let head = &rest[..pos];
                chunks.push(head.to_owned());
                // SAFETY-UTF8: as above.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        rest[pos..].trim_start()
                    }
                };
            }
            _ => {
                chunks.push(window.to_owned());
                // SAFETY-UTF8: `limit_byte` is a boundary (above).
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &rest[limit_byte..]
                    }
                };
            }
        }
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// Split for Telegram's hard limit ([`MAX_MESSAGE_CHARS`]).
#[must_use]
pub fn chunk_for_telegram(text: &str) -> Vec<String> {
    chunk_text(text, MAX_MESSAGE_CHARS)
}

/// Read the persisted offset (`<data-dir>/telegram-offset`): missing
/// or unparseable file means "start fresh" (`None`), never an error —
/// Telegram replays from the beginning, which is safe because the
/// allowlist gate runs before any turn.
pub fn load_offset(path: &std::path::Path) -> Option<i64> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<i64>().ok()
}

/// Persist the next offset to `<data-dir>/telegram-offset` (plain
/// decimal, atomic-ish via write-to-temp + rename in the same dir).
pub fn store_offset(path: &std::path::Path, offset: i64) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, offset.to_string())
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename offset file: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_empty_or_unset_is_an_error() {
        assert!(parse_allowlist(None).is_err());
        assert!(parse_allowlist(Some("")).is_err());
        assert!(parse_allowlist(Some("  , ")).is_err());
        // `*` is never an open mode for Telegram (C9).
        assert!(parse_allowlist(Some("*")).is_err());
        assert!(parse_allowlist(Some("123,*")).is_err());
        let err = parse_allowlist(None).expect_err("unset must fail");
        assert!(err.contains(ALLOWED_CHAT_IDS_ENV), "{err}");
        assert!(err.contains("no open mode"), "{err}");
    }

    #[test]
    fn allowlist_parses_and_rejects_garbage() {
        assert_eq!(
            parse_allowlist(Some("123, -456 ,789")).expect("parse"),
            vec![123, -456, 789]
        );
        assert_eq!(parse_allowlist(Some("1,1,2")).expect("dedupe"), vec![1, 2]);
        assert!(parse_allowlist(Some("123,abc")).is_err());
        assert!(is_allowed(&[1, 2], 2));
        assert!(!is_allowed(&[1, 2], 3));
    }

    #[test]
    fn chunking_never_exceeds_limit() {
        assert_eq!(chunk_text("short", 4096), vec!["short".to_owned()]);
        let long = "word ".repeat(2000); // 10_000 chars
        let chunks = chunk_for_telegram(&long);
        assert!(chunks.len() > 1, "{chunks:?}");
        for c in &chunks {
            assert!(
                c.chars().count() <= MAX_MESSAGE_CHARS,
                "{}",
                c.chars().count()
            );
            assert!(!c.is_empty());
        }
        // One giant token without whitespace: hard split, loss-free.
        let blob = "x".repeat(9000);
        let chunks = chunk_text(&blob, 4096);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.concat(), blob);
        // Multibyte chars count as chars, not bytes.
        let uni = "ü".repeat(5000);
        let chunks = chunk_text(&uni, 4096);
        assert_eq!(chunks.len(), 2);
        for c in &chunks {
            assert!(c.chars().count() <= 4096);
        }
        assert_eq!(chunk_text("", 10), vec![String::new()]);
    }

    #[test]
    fn mention_stripping_and_commands() {
        assert_eq!(strip_bot_mention("@mybot hello"), "hello");
        assert_eq!(strip_bot_mention("@mybot"), "");
        assert_eq!(strip_bot_mention("  @my_bot hi there "), "hi there");
        assert_eq!(strip_bot_mention("plain text"), "plain text");
        // A mention mid-text is not stripped.
        assert_eq!(strip_bot_mention("hi @mybot"), "hi @mybot");
        assert_eq!(classify_message("/start"), Command::Help);
        assert_eq!(classify_message("/help@mybot"), Command::Help);
        assert_eq!(classify_message("@mybot /help"), Command::Help);
        assert_eq!(classify_message("@mybot /new"), Command::New);
        assert_eq!(
            classify_message("@mybot do a thing"),
            Command::Turn("do a thing".to_owned())
        );
        assert_eq!(classify_message("/new please"), Command::New);
        assert_eq!(classify_message("@mybot"), Command::Ignore);
        assert_eq!(classify_message("   "), Command::Ignore);
        assert_eq!(
            classify_message("hello world"),
            Command::Turn("hello world".to_owned())
        );
    }

    #[test]
    fn parses_updates_and_skips_non_messages() {
        let body = r#"{"ok":true,"result":[
          {"update_id":10,"message":{"message_id":1,"from":{"id":7},"chat":{"id":123,"type":"private"},"text":"hi"}},
          {"update_id":11,"edited_message":{"message_id":2,"chat":{"id":123},"text":"edited"}},
          {"update_id":12,"message":{"message_id":3,"chat":{"id":-456,"type":"group"},"text":"@bot yo"}}
        ]}"#;
        let msgs = parse_updates(body).expect("parse");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].chat_id, 123);
        assert_eq!(msgs[0].from_id, Some(7));
        assert_eq!(msgs[0].text, "hi");
        assert_eq!(msgs[1].chat_id, -456);
        assert!(parse_updates("not json").is_err());
    }

    #[test]
    fn user_allowlist_parsing_and_authorization() {
        // Unset/empty = no user allowlist (not an error).
        assert_eq!(
            parse_user_allowlist(None).expect("unset"),
            Vec::<i64>::new()
        );
        assert_eq!(
            parse_user_allowlist(Some("  ")).expect("empty"),
            Vec::<i64>::new()
        );
        assert_eq!(
            parse_user_allowlist(Some("42, 7,42")).expect("parse"),
            vec![42, 7]
        );
        assert!(parse_user_allowlist(Some("*")).is_err());
        assert!(parse_user_allowlist(Some("42,abc")).is_err());
        let err = parse_user_allowlist(Some("abc")).expect_err("garbage must fail");
        assert!(err.contains(ALLOWED_USER_IDS_ENV), "{err}");

        // User list set: from_id must be listed (missing = refused).
        assert!(user_allowed(&[42], -100, Some(42)));
        assert!(!user_allowed(&[42], -100, Some(999)));
        assert!(!user_allowed(&[42], -100, None));
        assert!(user_allowed(&[42], 42, Some(42)));
        assert!(!user_allowed(&[42], 42, Some(999)));
        // No user list: private chats pass on chat id, groups refused.
        assert!(user_allowed(&[], 42, Some(42)));
        assert!(user_allowed(&[], 42, None));
        assert!(!user_allowed(&[], -100, Some(42)));
    }

    #[test]
    fn offset_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "pc-telegram-offset-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(OFFSET_FILE_NAME);
        assert_eq!(load_offset(&path), None);
        store_offset(&path, 42).expect("store");
        assert_eq!(load_offset(&path), Some(42));
        store_offset(&path, 43).expect("store again");
        assert_eq!(load_offset(&path), Some(43));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
