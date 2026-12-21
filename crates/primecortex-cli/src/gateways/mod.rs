//! Shared multi-platform chat gateway plumbing (`discord`, `slack`, `whatsapp`).
//!
//! Every gateway enforces an explicit allowlist, isolates one [`Session`] +
//! message history per channel/sender key, and delegates turns through
//! [`GatewayDriver`] so tests can drive everything with fake loopback servers.

pub mod discord;
pub mod nextcloud_talk;
mod nextcloud_talk_tts;
pub mod slack;
pub mod whatsapp;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use primecortex_core::Agent;
use primecortex_tools::ToolContext;
use primecortex_types::{Message, Session};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

type HmacSha256 = Hmac<Sha256>;

/// One turn driver shared by Discord, Slack, and WhatsApp gateways.
#[async_trait]
pub trait GatewayDriver: Send + Sync {
    /// Run a single user prompt inside `channel_key`'s session and return the assistant reply.
    async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String>;

    /// Reset/drop `channel_key`'s conversation history (`/new` or `/reset`).
    async fn reset_session(&self, channel_key: &str);
}

/// Default per-(channel, user) history cap kept by the gateway session
/// driver (most recent messages; older turns drop off the front).
pub const DEFAULT_MAX_HISTORY_MESSAGES: usize = 200;
/// Default per-sender turn rate (messages/min) enforced by gateways.
pub const DEFAULT_MAX_TURNS_PER_MINUTE: usize = 20;
/// Default cap on concurrently running gateway turns (all senders).
pub const DEFAULT_MAX_CONCURRENT_TURNS: usize = 8;
/// Default lifetime of a Nextcloud Talk call-bridge ticket (single use).
pub const CALL_BRIDGE_TICKET_TTL_SECS: u64 = 60;

struct Slot {
    session: Session,
    history: Vec<Message>,
}

/// Production [`GatewayDriver`] backed by [`primecortex_core::Agent`].
pub struct AgentGatewayDriver {
    build_agent: Box<dyn Fn(Session) -> Agent + Send + Sync>,
    new_session: Box<dyn Fn() -> Session + Send + Sync>,
    cwd: String,
    slots: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
    /// Cap on retained history messages per session (0 = unbounded,
    /// only reachable via the test-only builder).
    max_history_messages: usize,
}

impl AgentGatewayDriver {
    /// Build a driver from closures constructing fresh sessions and agents.
    pub fn new(
        build_agent: impl Fn(Session) -> Agent + Send + Sync + 'static,
        new_session: impl Fn() -> Session + Send + Sync + 'static,
        cwd: impl Into<String>,
    ) -> Self {
        Self::with_limits(build_agent, new_session, cwd, DEFAULT_MAX_HISTORY_MESSAGES)
    }

    /// Build a driver with an explicit per-session history cap.
    pub fn with_limits(
        build_agent: impl Fn(Session) -> Agent + Send + Sync + 'static,
        new_session: impl Fn() -> Session + Send + Sync + 'static,
        cwd: impl Into<String>,
        max_history_messages: usize,
    ) -> Self {
        Self {
            build_agent: Box::new(build_agent),
            new_session: Box::new(new_session),
            cwd: cwd.into(),
            slots: Mutex::new(HashMap::new()),
            max_history_messages,
        }
    }

    /// Retained-history cap in messages (0 = unbounded).
    #[must_use]
    pub fn max_history_messages(&self) -> usize {
        self.max_history_messages
    }

    /// Trim `history` to the configured cap, dropping from the front.
    fn trim_history(&self, history: &mut Vec<Message>) {
        if self.max_history_messages > 0 && history.len() > self.max_history_messages {
            let drop = history.len() - self.max_history_messages;
            history.drain(..drop);
        }
    }

    async fn slot(&self, key: &str) -> Arc<Mutex<Slot>> {
        let mut map = self.slots.lock().await;
        map.entry(key.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Slot {
                    session: (self.new_session)(),
                    history: Vec::new(),
                }))
            })
            .clone()
    }
}

#[async_trait]
impl GatewayDriver for AgentGatewayDriver {
    async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String> {
        let slot = self.slot(channel_key).await;
        let mut guard = slot.lock().await;
        let agent = (self.build_agent)(guard.session.clone());
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: guard.session.id.to_string(),
        };
        let mut history = std::mem::take(&mut guard.history);
        let outcome = agent.run_turn(&mut history, prompt.to_owned(), &ctx).await;
        self.trim_history(&mut history);
        guard.history = history;
        match outcome {
            Ok(out) => {
                if out.text.trim().is_empty() {
                    Ok("(done; no text response)".to_owned())
                } else {
                    Ok(out.text)
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    async fn reset_session(&self, channel_key: &str) {
        self.slots.lock().await.remove(channel_key);
    }
}

/// Parse a comma-separated allowlist env var (empty fails closed).
///
/// `*` is the explicit all-senders opt-in and is **rejected** unless
/// `allow_any_sender` is true — every caller must pass the CLI's
/// `--allow-any-sender` flag through, so an accidental `*` in an env
/// file never silently opens the gateway. Pass `allow_any_sender=true`
/// only from the flag-gated startup path.
pub fn parse_allowlist(raw: Option<&str>) -> Result<Allowlist, String> {
    parse_allowlist_gated(raw, false)
}

/// [`parse_allowlist`] with the explicit `--allow-any-sender` control.
///
/// `allow_any_sender == true` admits the `*` wildcard (callers must
/// have warned the operator); it never relaxes the empty fail-closed
/// rule.
pub fn parse_allowlist_gated(
    raw: Option<&str>,
    allow_any_sender: bool,
) -> Result<Allowlist, String> {
    let val = raw.map(str::trim).unwrap_or("");
    if val.is_empty() {
        return Err(
            "allowlist env var is unset or empty (fail-closed; set comma-separated IDs)".into(),
        );
    }
    if val == "*" {
        if !allow_any_sender {
            return Err(
                "allowlist '*' rejected: pass --allow-any-sender to open the gateway to any sender"
                    .into(),
            );
        }
        return Ok(Allowlist::Wildcard);
    }
    let set: HashSet<String> = val
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if set.iter().any(|s| s == "*") {
        if !allow_any_sender {
            return Err(
                "allowlist '*' rejected: pass --allow-any-sender to open the gateway to any sender"
                    .into(),
            );
        }
        return Ok(Allowlist::Wildcard);
    }
    if set.is_empty() {
        return Err("allowlist contained no valid IDs".into());
    }
    Ok(Allowlist::Exact(set))
}

/// Whether the parsed allowlist is the any-sender wildcard.
#[must_use]
pub fn is_wildcard_allowlist(raw: &Allowlist) -> bool {
    matches!(raw, Allowlist::Wildcard)
}

/// Channel/sender authorization rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowlist {
    /// Explicit `*` opt-in.
    Wildcard,
    /// Exact ID set.
    Exact(HashSet<String>),
}

impl Allowlist {
    /// Whether `id` is authorized.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Exact(set) => set.contains(id),
        }
    }

    /// Human-readable summary for startup logs (never secrets).
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Wildcard => "* (any sender)".to_owned(),
            Self::Exact(set) => {
                let mut ids: Vec<&str> = set.iter().map(String::as_str).collect();
                ids.sort();
                ids.join(",")
            }
        }
    }
}

/// Split `text` into platform-bounded chunks without breaking UTF-8 boundaries.
#[must_use]
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(64);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec!["(empty response)".to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        if rest.chars().count() <= limit {
            chunks.push(rest.to_owned());
            break;
        }
        let mut split_byte = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(b, _)| b);
        // SAFETY-UTF8: `split_byte` comes from `char_indices` on `rest`.
        #[allow(clippy::string_slice)]
        let head = &rest[..split_byte];
        if let Some(nl) = head.rfind('\n')
            && nl > split_byte / 2
        {
            split_byte = nl + 1;
        }
        // SAFETY-UTF8: `split_byte` is a boundary (char index / newline).
        #[allow(clippy::string_slice)]
        let chunk = &rest[..split_byte];
        chunks.push(chunk.trim_end().to_owned());
        // SAFETY-UTF8: as above.
        rest = {
            #[allow(clippy::string_slice)]
            {
                rest[split_byte..].trim_start()
            }
        };
    }
    chunks
}

/// Constant-time-ish lowercase hex comparison for HMAC-SHA256 verification.
#[must_use]
pub fn verify_hmac_sha256_hex(secret: &str, message: &[u8], expected_hex: &str) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(message);
    let actual: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual.len() != expected.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in actual.bytes().zip(expected.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Constant-time equality for token/secret strings.
///
/// Hashes both sides with SHA-256 first so differing lengths do not
/// take an early-exit path and the compare runs over a fixed 32-byte
/// digest. Use for webhook verify tokens and ticket checks.
#[must_use]
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    use sha2::Digest as _;
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    let mut diff = 0_u8;
    for (x, y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Whether `ts_str` (unix seconds, possibly fractional) is within
/// `window` of `now_unix`. Unparseable timestamps fail closed.
#[must_use]
pub fn timestamp_within_window(ts_str: &str, now_unix: i64, window_secs: i64) -> bool {
    let ts_str = ts_str.trim();
    if ts_str.is_empty() {
        return false;
    }
    let ts: i64 = match ts_str.parse::<i64>() {
        Ok(v) => v,
        Err(_) => match ts_str.parse::<f64>() {
            Ok(v) if v.is_finite() => v as i64,
            _ => return false,
        },
    };
    (now_unix - ts).abs() <= window_secs
}

/// Per-sender sliding-window turn rate limiter (in-memory).
///
/// Each sender keeps only the timestamps inside the current window;
/// `try_acquire` records a turn and returns `false` once the sender
/// has already used `max_per_window` turns in the window.
#[derive(Debug)]
pub struct SenderRateLimiter {
    max_per_window: usize,
    window: Duration,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SenderRateLimiter {
    /// Limiter allowing `max_per_window` turns per `window` per sender.
    #[must_use]
    pub fn new(max_per_window: usize, window: Duration) -> Self {
        Self {
            max_per_window,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Record one attempted turn for `sender`; `true` if within limit.
    pub async fn try_acquire(&self, sender: &str) -> bool {
        if self.max_per_window == 0 {
            return false;
        }
        let now = Instant::now();
        let cutoff = now.checked_sub(self.window).unwrap_or(now);
        let mut map = self.hits.lock().await;
        let entry = map.entry(sender.to_owned()).or_default();
        while matches!(entry.front(), Some(t) if *t <= cutoff) {
            entry.pop_front();
        }
        if entry.len() >= self.max_per_window {
            return false;
        }
        entry.push_back(now);
        true
    }

    /// [`Self::try_acquire`] under an explicit clock (tests).
    pub async fn try_acquire_at(&self, sender: &str, now: Instant) -> bool {
        if self.max_per_window == 0 {
            return false;
        }
        let cutoff = now.checked_sub(self.window).unwrap_or(now);
        let mut map = self.hits.lock().await;
        let entry = map.entry(sender.to_owned()).or_default();
        while matches!(entry.front(), Some(t) if *t <= cutoff) {
            entry.pop_front();
        }
        if entry.len() >= self.max_per_window {
            return false;
        }
        entry.push_back(now);
        true
    }
}

use std::collections::VecDeque;

/// Shared gateway capacity: a per-sender rate limiter plus a global
/// semaphore capping concurrently running turns.
#[derive(Clone, Debug)]
pub struct GatewayLimits {
    /// Per-sender limiter (`max_per_window` per minute by default).
    pub rate_limiter: Arc<SenderRateLimiter>,
    /// Global concurrent-turn semaphore (permits = max concurrent).
    pub turn_semaphore: Arc<Semaphore>,
}

impl GatewayLimits {
    /// Defaults: [`DEFAULT_MAX_TURNS_PER_MINUTE`] per sender,
    /// [`DEFAULT_MAX_CONCURRENT_TURNS`] concurrent turns.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_TURNS_PER_MINUTE, DEFAULT_MAX_CONCURRENT_TURNS)
    }

    /// Explicit caps (both clamped to at least 1).
    #[must_use]
    pub fn with_limits(max_turns_per_minute: usize, max_concurrent_turns: usize) -> Self {
        Self {
            rate_limiter: Arc::new(SenderRateLimiter::new(
                max_turns_per_minute.max(1),
                Duration::from_secs(60),
            )),
            turn_semaphore: Arc::new(Semaphore::new(max_concurrent_turns.max(1))),
        }
    }

    /// Try to admit one turn for `sender`: checks the per-sender
    /// rate, then claims a global permit without blocking. Returns
    /// the permit to hold for the turn's duration, or `None` when
    /// either limit is hit (caller drops/refuses the turn).
    pub async fn try_admit(&self, sender: &str) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if !self.rate_limiter.try_acquire(sender).await {
            return None;
        }
        Arc::clone(&self.turn_semaphore).try_acquire_owned().ok()
    }
}

impl Default for GatewayLimits {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_fails_closed_when_empty_and_supports_wildcard_or_ids() {
        assert!(parse_allowlist(None).is_err());
        assert!(parse_allowlist(Some("  ")).is_err());
        // `*` without --allow-any-sender is rejected (C9).
        let err = parse_allowlist(Some("*")).expect_err("bare wildcard must be rejected");
        assert!(err.contains("--allow-any-sender"), "{err}");
        assert!(parse_allowlist(Some("ch1,*")).is_err());
        // Explicit opt-in admits the wildcard.
        assert!(
            parse_allowlist_gated(Some("*"), true)
                .unwrap()
                .contains("123")
        );
        assert!(
            parse_allowlist_gated(Some("ch1,*"), true)
                .unwrap()
                .contains("anyone")
        );
        let exact = parse_allowlist(Some("ch1, ch2")).unwrap();
        assert!(exact.contains("ch1"));
        assert!(!exact.contains("ch3"));
        assert!(is_wildcard_allowlist(
            &parse_allowlist_gated(Some("*"), true).unwrap()
        ));
        assert!(!is_wildcard_allowlist(&exact));
    }

    #[test]
    fn constant_time_eq_and_timestamp_window() {
        assert!(constant_time_eq_str("verify-me", "verify-me"));
        assert!(!constant_time_eq_str("verify-me", "verify-ME"));
        assert!(!constant_time_eq_str("short", "a-much-longer-token-value"));
        assert!(timestamp_within_window("1700000000", 1_700_000_100, 300));
        assert!(timestamp_within_window("1700000300", 1_700_000_000, 300));
        assert!(!timestamp_within_window("1700000000", 1_700_000_301, 300));
        assert!(!timestamp_within_window("", 1_700_000_000, 300));
        assert!(!timestamp_within_window("soon", 1_700_000_000, 300));
    }

    #[tokio::test]
    async fn sender_rate_limiter_caps_per_sender_and_window() {
        let lim = SenderRateLimiter::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(lim.try_acquire_at("alice", t0).await);
        assert!(lim.try_acquire_at("alice", t0).await);
        assert!(!lim.try_acquire_at("alice", t0).await, "third turn refused");
        assert!(
            lim.try_acquire_at("bob", t0).await,
            "other sender unaffected"
        );
        let later = t0 + Duration::from_secs(61);
        assert!(lim.try_acquire_at("alice", later).await, "window slides");
    }

    #[tokio::test]
    async fn gateway_limits_cap_concurrent_turns() {
        let limits = GatewayLimits::with_limits(100, 1);
        let first = limits.try_admit("alice").await.expect("first admitted");
        assert!(
            limits.try_admit("bob").await.is_none(),
            "concurrency cap refuses second turn"
        );
        drop(first);
        assert!(limits.try_admit("bob").await.is_some(), "permit frees up");
    }

    #[test]
    fn chunk_text_splits_cleanly() {
        let long = "a\n".repeat(120);
        let chunks = chunk_text(&long, 80);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 80));
    }

    #[test]
    fn hmac_sha256_hex_verifies_valid_and_rejects_tampered() {
        let mut mac = HmacSha256::new_from_slice(b"s3cr3t").unwrap();
        mac.update(b"payload");
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify_hmac_sha256_hex("s3cr3t", b"payload", &sig));
        assert!(!verify_hmac_sha256_hex("s3cr3t", b"tampered", &sig));
    }
}
