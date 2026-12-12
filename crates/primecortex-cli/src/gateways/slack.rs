//! Native Slack Events API HTTP webhook + `chat.postMessage` gateway (`primecortex slack`).

use super::{Allowlist, GatewayDriver, chunk_text, verify_hmac_sha256_hex};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Slack single-message safety limit.
pub const SLACK_MAX_CHARS: usize = 3900;
/// Default Slack REST API base URL.
pub const DEFAULT_SLACK_API: &str = "https://slack.com/api";

/// Shared Axum state for the Slack Events API listener.
#[derive(Clone)]
pub struct SlackState {
    /// Bot OAuth token (`PRIMECORTEX_SLACK_BOT_TOKEN`).
    pub bot_token: String,
    /// Signing secret (`PRIMECORTEX_SLACK_SIGNING_SECRET`).
    pub signing_secret: String,
    /// Channel ID allowlist (`PRIMECORTEX_SLACK_ALLOWED_CHANNELS`).
    pub allowlist: Allowlist,
    /// REST base URL.
    pub api_base: String,
    /// Shared HTTP client.
    pub http: reqwest::Client,
    /// Agent driver.
    pub driver: Arc<dyn GatewayDriver>,
}

/// Build the Axum router serving `POST /slack/events`.
pub fn slack_router(state: SlackState) -> Router {
    Router::new()
        .route("/slack/events", post(handle_slack_event))
        .with_state(Arc::new(state))
}

/// Run the Slack Events API HTTP server.
pub async fn run_slack_gateway(bind: &str, state: SlackState) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("primecortex slack listening on http://{bind}/slack/events");
    axum::serve(listener, slack_router(state)).await?;
    Ok(())
}

async fn handle_slack_event(
    State(state): State<Arc<SlackState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let ts = headers
        .get("x-slack-request-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sig = headers
        .get("x-slack-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(hex) = sig.strip_prefix("v0=") else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing X-Slack-Signature"})),
        );
    };
    let mut base_string = format!("v0:{ts}:").into_bytes();
    base_string.extend_from_slice(&body);
    if !verify_hmac_sha256_hex(&state.signing_secret, &base_string, hex) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid slack signature"})),
        );
    }

    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid json"})),
        );
    };
    if payload.get("type").and_then(serde_json::Value::as_str) == Some("url_verification") {
        let challenge = payload
            .get("challenge")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return (StatusCode::OK, Json(json!({"challenge": challenge})));
    }
    let Some(ev) = payload.get("event") else {
        return (StatusCode::OK, Json(json!({"ok": true})));
    };
    if ev.get("bot_id").is_some() {
        return (StatusCode::OK, Json(json!({"ok": true})));
    }
    let channel = ev
        .get("channel")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    let text = ev
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if channel.is_empty() || text.is_empty() || !state.allowlist.contains(&channel) {
        return (StatusCode::OK, Json(json!({"ok": true})));
    }
    let thread_ts = ev
        .get("thread_ts")
        .or_else(|| ev.get("ts"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);

    let st = Arc::clone(&state);
    tokio::spawn(async move {
        if text.eq_ignore_ascii_case("/new") || text.eq_ignore_ascii_case("/reset") {
            st.driver.reset_session(&channel).await;
            let _ = post_slack_reply(
                &st,
                &channel,
                thread_ts.as_deref(),
                "Started a fresh session.",
            )
            .await;
            return;
        }
        let reply = match st.driver.run_turn(&channel, &text).await {
            Ok(r) => r,
            Err(e) => format!("error: {e}"),
        };
        let _ = post_slack_reply(&st, &channel, thread_ts.as_deref(), &reply).await;
    });

    (StatusCode::OK, Json(json!({"ok": true})))
}

async fn post_slack_reply(
    state: &SlackState,
    channel: &str,
    thread_ts: Option<&str>,
    text: &str,
) -> anyhow::Result<()> {
    let url = format!("{}/chat.postMessage", state.api_base.trim_end_matches('/'));
    for chunk in chunk_text(text, SLACK_MAX_CHARS) {
        let mut body = json!({"channel": channel, "text": chunk});
        if let Some(ts) = thread_ts {
            body["thread_ts"] = json!(ts);
        }
        let _ = state
            .http
            .post(&url)
            .bearer_auth(&state.bot_token)
            .json(&body)
            .send()
            .await?;
    }
    Ok(())
}

/// Build default HTTP client for Slack REST calls.
#[must_use]
pub fn default_slack_http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    struct FakeDriver;
    #[async_trait::async_trait]
    impl GatewayDriver for FakeDriver {
        async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("slack[{channel_key}]: {prompt}"))
        }
        async fn reset_session(&self, _channel_key: &str) {}
    }

    #[tokio::test]
    async fn slack_verifies_hmac_challenge_and_posts_reply() {
        let posted: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_srv = Arc::clone(&posted);
        let mock_slack = Router::new().route(
            "/chat.postMessage",
            post(move |Json(body): Json<serde_json::Value>| {
                let posted_srv = Arc::clone(&posted_srv);
                async move {
                    posted_srv.lock().unwrap().push((
                        body["channel"].as_str().unwrap_or_default().to_owned(),
                        body["text"].as_str().unwrap_or_default().to_owned(),
                    ));
                    Json(json!({"ok": true}))
                }
            }),
        );
        let slack_api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slack_api_addr = slack_api_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(slack_api_listener, mock_slack).await;
        });

        let state = SlackState {
            bot_token: "xoxb-fake".into(),
            signing_secret: "slack-secret".into(),
            allowlist: crate::gateways::parse_allowlist(Some("C123")).unwrap(),
            api_base: format!("http://{slack_api_addr}"),
            http: default_slack_http(),
            driver: Arc::new(FakeDriver),
        };
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(gw_listener, slack_router(state)).await;
        });

        let event_body = json!({
            "type": "event_callback",
            "event": {"type": "app_mention", "channel": "C123", "text": "ping slack", "ts": "1.2"}
        })
        .to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(b"slack-secret").unwrap();
        mac.update(format!("v0:1700000000:{event_body}").as_bytes());
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        let resp = reqwest::Client::new()
            .post(format!("http://{gw_addr}/slack/events"))
            .header("x-slack-request-timestamp", "1700000000")
            .header("x-slack-signature", format!("v0={sig}"))
            .body(event_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let got = posted.lock().unwrap().clone();
        assert_eq!(got, vec![("C123".into(), "slack[C123]: ping slack".into())]);
    }
}
