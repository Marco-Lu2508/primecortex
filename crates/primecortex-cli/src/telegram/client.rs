//! Minimal Telegram Bot API client over the workspace `reqwest`:
//! `getUpdates` long-polling and `sendMessage`, with bounded
//! exponential backoff on network errors, HTTP 429 and 5xx.
//!
//! The bot token lives only in this struct (built from
//! [`super::types::bot_token_from_env`]); it is used to build request
//! URLs and is never logged — error strings name the operation, not
//! the URL.

use super::types::{IncomingMessage, POLL_TIMEOUT_SECS, parse_updates};
use std::time::Duration;

/// Default first retry delay after a failed poll/send.
pub const DEFAULT_BACKOFF: Duration = Duration::from_secs(1);
/// Hard cap for the exponential backoff.
const MAX_BACKOFF_SECS: u64 = 30;
/// Bounded retries before a `sendMessage` gives up (polling loops
/// forever by design, backoff between rounds instead).
const SEND_MAX_ATTEMPTS: usize = 4;

/// Which step failed (kept token-free for logs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Network/transport failure (message from reqwest, no URL).
    Transport(String),
    /// Telegram answered `ok: false` (or a non-2xx without JSON).
    Api {
        /// HTTP status when known.
        status: Option<u16>,
        /// Telegram `error_code` when known.
        code: Option<i64>,
        /// Human-readable description (Telegram's, token-free).
        description: String,
        /// `retry_after` seconds from a 429 payload, when present.
        retry_after: Option<u64>,
    },
    /// Response body did not parse.
    BadBody(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Transport(msg) => write!(f, "telegram transport error: {msg}"),
            ApiError::Api {
                status,
                code,
                description,
                retry_after,
            } => write!(
                f,
                "telegram api error (status={status:?} code={code:?} retry_after={retry_after:?}): {description}"
            ),
            ApiError::BadBody(msg) => write!(f, "telegram response parse error: {msg}"),
        }
    }
}

impl std::error::Error for ApiError {}

/// Whether a failed call is worth retrying after a backoff
/// (network, 429, 5xx) rather than being a permanent rejection.
#[must_use]
pub fn is_retryable(err: &ApiError) -> bool {
    match err {
        ApiError::Transport(_) => true,
        ApiError::BadBody(_) => false,
        ApiError::Api { status, code, .. } => {
            matches!(status, Some(429) | Some(500..=599))
                || matches!(code, Some(429) | Some(500..=599))
        }
    }
}

/// Backoff for attempt `n` (0-based failure count), honouring a
/// Telegram `retry_after` hint when present. Deterministic (no
/// jitter): tests must stay reproducible.
#[must_use]
pub fn backoff_for(attempt: u32, err: Option<&ApiError>) -> Duration {
    if let Some(ApiError::Api {
        retry_after: Some(secs),
        ..
    }) = err
    {
        return Duration::from_secs((*secs).clamp(1, MAX_BACKOFF_SECS));
    }
    let factor = 1u64.checked_shl(attempt.min(5)).unwrap_or(32);
    Duration::from_secs((factor).min(MAX_BACKOFF_SECS))
}

/// HTTP client for the Bot API. Holds the token privately; the only
/// public surfaces are the poll/send calls.
pub struct TelegramClient {
    http: reqwest::Client,
    api_base: String,
    token: String,
}

impl TelegramClient {
    /// Build a client for `api_base` (e.g. `https://api.telegram.org`
    /// or a loopback mock in tests).
    #[must_use]
    pub fn new(api_base: impl Into<String>, token: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            token: token.into(),
        }
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/{method}", self.api_base)
    }

    fn redact_transport(&self, err: impl std::fmt::Display) -> ApiError {
        let raw = err.to_string();
        let clean = if self.token.is_empty() {
            raw
        } else {
            raw.replace(&self.token, "[REDACTED]")
        };
        ApiError::Transport(clean)
    }

    /// One `getUpdates` long-poll round. `offset` is `None` on the
    /// very first poll of a fresh data dir.
    pub async fn get_updates(&self, offset: Option<i64>) -> Result<Vec<IncomingMessage>, ApiError> {
        let mut body = serde_json::json!({
            "timeout": POLL_TIMEOUT_SECS,
            "allowed_updates": ["message"],
        });
        if let Some(off) = offset {
            body["offset"] = serde_json::json!(off);
        }
        let url = self.method_url(&format!("bot{}/getUpdates", self.token));
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| self.redact_transport(e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| self.redact_transport(e))?;
        check_ok(status, &text)?;
        parse_updates(&text).map_err(ApiError::BadBody)
    }

    /// Send one message chunk with bounded retries on retryable
    /// errors (429/5xx/network). Non-retryable API errors fail fast.
    pub async fn send_message(&self, chat_id: i64, text: &str) -> Result<(), ApiError> {
        let body = serde_json::json!({ "chat_id": chat_id, "text": text });
        self.post_method_with_retry("sendMessage", &body).await
    }

    pub(crate) async fn post_method_with_retry(
        &self,
        method: &str,
        body: &serde_json::Value,
    ) -> Result<(), ApiError> {
        let url = self.method_url(&format!("bot{}/{method}", self.token));
        let mut attempt: u32 = 0;
        loop {
            match self.send_once(&url, body).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if !is_retryable(&err) || attempt + 1 >= SEND_MAX_ATTEMPTS as u32 {
                        return Err(err);
                    }
                    let wait = backoff_for(attempt, Some(&err));
                    attempt += 1;
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    async fn send_once(&self, url: &str, body: &serde_json::Value) -> Result<(), ApiError> {
        let resp = self
            .http
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| self.redact_transport(e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| self.redact_transport(e))?;
        check_ok(status, &text)
    }
}

/// Interpret a Bot API response body: `{"ok":true,...}` passes,
/// anything else becomes a token-free [`ApiError`].
fn check_ok(status: u16, body: &str) -> Result<(), ApiError> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return Err(if (500..=599).contains(&status) || status == 429 {
                ApiError::Api {
                    status: Some(status),
                    code: None,
                    description: format!("non-JSON error body ({} bytes)", body.len()),
                    retry_after: None,
                }
            } else {
                ApiError::BadBody(e.to_string())
            });
        }
    };
    if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(());
    }
    let code = value.get("error_code").and_then(serde_json::Value::as_i64);
    let description = value
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown telegram error")
        .to_owned();
    let retry_after = value
        .get("parameters")
        .and_then(|p| p.get("retry_after"))
        .and_then(serde_json::Value::as_u64);
    Err(ApiError::Api {
        status: Some(status),
        code,
        description,
        retry_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_honours_retry_after() {
        assert_eq!(backoff_for(0, None), Duration::from_secs(1));
        assert_eq!(backoff_for(1, None), Duration::from_secs(2));
        assert_eq!(backoff_for(2, None), Duration::from_secs(4));
        assert_eq!(backoff_for(10, None), Duration::from_secs(30));
        let err = ApiError::Api {
            status: Some(429),
            code: Some(429),
            description: "Too Many Requests".to_owned(),
            retry_after: Some(7),
        };
        assert_eq!(backoff_for(0, Some(&err)), Duration::from_secs(7));
        assert!(is_retryable(&err));
        assert!(is_retryable(&ApiError::Transport("conn reset".to_owned())));
        assert!(!is_retryable(&ApiError::Api {
            status: Some(400),
            code: Some(400),
            description: "Bad Request".to_owned(),
            retry_after: None,
        }));
    }

    #[test]
    fn check_ok_reads_error_payloads() {
        check_ok(200, r#"{"ok":true,"result":[]}"#).expect("ok");
        let err = check_ok(
            429,
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#,
        )
        .expect_err("429 must fail");
        match err {
            ApiError::Api {
                status,
                code,
                retry_after,
                ..
            } => {
                assert_eq!(status, Some(429));
                assert_eq!(code, Some(429));
                assert_eq!(retry_after, Some(3));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
    }
}
