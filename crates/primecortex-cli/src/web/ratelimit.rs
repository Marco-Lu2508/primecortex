//! Per-IP rate limiting with exponential-backoff lockout and the
//! single-use scoped WebSocket ticket store.

use super::err_json;
use super::*;
use std::time::Instant;

#[derive(Debug, Clone)]
struct AttemptState {
    failures: Vec<Instant>,
    locked_until: Option<Instant>,
    lock_strikes: u32,
}

/// Per-key failure limiter with exponential-backoff lockout: 10
/// failures inside 15 minutes locks the key; each repeat lockout
/// doubles the duration (15 min, 30 min, ... capped at 4 h).
pub struct IpRateLimiter {
    inner: Mutex<HashMap<String, AttemptState>>,
}

const FAILURE_WINDOW_SECS: u64 = 900;

impl Default for IpRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl IpRateLimiter {
    /// New empty limiter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `key` is currently locked out.
    pub async fn is_locked(&self, key: &str) -> bool {
        let mut map = self.inner.lock().await;
        let now = Instant::now();
        let Some(st) = map.get_mut(key) else {
            return false;
        };
        st.failures
            .retain(|t| now.duration_since(*t).as_secs() < FAILURE_WINDOW_SECS);
        if st.failures.is_empty() && st.locked_until.is_none_or(|u| u <= now) {
            map.remove(key);
            return false;
        }
        st.locked_until.is_some_and(|u| u > now)
    }

    /// Record one credential failure for `key`; locks at 10 within
    /// the window.
    pub async fn record_failure(&self, key: &str) {
        let now = Instant::now();
        let mut map = self.inner.lock().await;
        let st = map.entry(key.to_owned()).or_insert(AttemptState {
            failures: Vec::new(),
            locked_until: None,
            lock_strikes: 0,
        });
        st.failures
            .retain(|t| now.duration_since(*t).as_secs() < FAILURE_WINDOW_SECS);
        st.failures.push(now);
        if st.failures.len() >= 10 && st.locked_until.is_none_or(|u| u <= now) {
            let shift = st.lock_strikes.min(4);
            let lock_secs = 900u64.checked_shl(shift).unwrap_or(14_400).min(14_400);
            st.locked_until = Some(now + Duration::from_secs(lock_secs));
            st.lock_strikes = st.lock_strikes.saturating_add(1);
        }
    }

    /// Clear all failure state for `key` (successful auth).
    pub async fn record_success(&self, key: &str) {
        self.inner.lock().await.remove(key);
    }
}

/// Single-use WebSocket ticket (60 s TTL), scoped to one WS surface.
#[derive(Debug, Clone)]
pub struct WsTicket {
    /// Surface the ticket authorizes: `terminal` | `browser` | `live`.
    pub scope: String,
    /// Expiry instant.
    pub expires_at: Instant,
}

/// Ticket lifetime for WebSocket upgrades.
pub const WS_TICKET_TTL_SECS: u64 = 60;

/// Scope required for a WS path, if any.
#[must_use]
pub fn ws_ticket_scope_for_path(path: &str) -> Option<&'static str> {
    if path.starts_with("/api/terminal/ws/") {
        Some("terminal")
    } else if path.starts_with("/api/browser/ws/") {
        Some("browser")
    } else if path == "/api/live/ws" || path == "/api/live/openai/ws" {
        Some("live")
    } else {
        None
    }
}

/// Consume (remove) a single-use ticket from a WS upgrade URI.
/// Returns true only when the ticket exists, is unexpired, and its
/// scope matches the request path. Awaits the ticket lock: a
/// `try_lock` failure under contention must never refuse a valid
/// ticket (single-use and scope checks are unchanged).
pub(crate) async fn consume_ws_ticket(state: &WebState, uri: &axum::http::Uri) -> bool {
    let Some(scope) = ws_ticket_scope_for_path(uri.path()) else {
        return false;
    };
    let Some(ticket) = uri.query().and_then(|q| {
        q.split('&')
            .find_map(|pair| pair.strip_prefix("ticket="))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }) else {
        return false;
    };
    let mut guard = state.ws_tickets.lock().await;
    let now = Instant::now();
    guard.retain(|_, t| t.expires_at > now);
    match guard.remove(ticket) {
        Some(t) => t.scope == scope,
        None => false,
    }
}

#[derive(Deserialize)]
pub(crate) struct WsTicketBody {
    pub(crate) scope: String,
}

/// `POST /api/ws-ticket` — behind the auth gate; mints a single-use
/// 60 s ticket for one WebSocket surface (`terminal`/`browser`/`live`).
pub(crate) async fn ws_ticket_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<WsTicketBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !matches!(body.scope.as_str(), "terminal" | "browser" | "live") {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "scope must be terminal, browser, or live",
        ));
    }
    let ticket = uuid::Uuid::new_v4().to_string();
    {
        let mut guard = state.ws_tickets.lock().await;
        let now = Instant::now();
        guard.retain(|_, t| t.expires_at > now);
        guard.insert(
            ticket.clone(),
            WsTicket {
                scope: body.scope.clone(),
                expires_at: now + Duration::from_secs(WS_TICKET_TTL_SECS),
            },
        );
    }
    Ok(Json(serde_json::json!({
        "ticket": ticket,
        "scope": body.scope,
        "expires_in_secs": WS_TICKET_TTL_SECS,
    })))
}
