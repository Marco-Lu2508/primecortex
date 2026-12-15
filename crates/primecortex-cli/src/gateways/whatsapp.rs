//! Native Meta WhatsApp Cloud API webhook + send gateway (`primecortex whatsapp`).

use super::{
    Allowlist, GatewayDriver, GatewayLimits, chunk_text, constant_time_eq_str,
    verify_hmac_sha256_hex,
};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// WhatsApp Cloud API text message character cap.
pub const WHATSAPP_MAX_CHARS: usize = 4000;
/// Default Meta Graph API base URL.
pub const DEFAULT_WHATSAPP_API: &str = "https://graph.facebook.com/v21.0";

/// Shared Axum state for the WhatsApp Cloud API webhook server.
#[derive(Clone)]
pub struct WhatsAppState {
    /// Cloud API access token (`PRIMECORTEX_WHATSAPP_TOKEN`).
    pub access_token: String,
    /// Business phone number ID (`PRIMECORTEX_WHATSAPP_PHONE_ID`).
    pub phone_number_id: String,
    /// Webhook verify token (`PRIMECORTEX_WHATSAPP_VERIFY_TOKEN`).
    pub verify_token: String,
    /// Meta app secret for `X-Hub-Signature-256`
    /// (`PRIMECORTEX_WHATSAPP_APP_SECRET`) — **mandatory**: the
    /// webhook refuses every POST without a valid signature.
    pub app_secret: String,
    /// Allowed sender phone numbers (`PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS`).
    pub allowlist: Allowlist,
    /// Graph API base URL.
    pub api_base: String,
    /// Shared HTTP client.
    pub http: reqwest::Client,
    /// Agent driver.
    pub driver: Arc<dyn GatewayDriver>,
    /// Per-sender rate + global concurrency limits.
    pub limits: GatewayLimits,
}

#[derive(Deserialize)]
struct VerifyQuery {
    #[serde(rename = "hub.mode")]
    mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    token: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
}

/// Build the Axum router serving `GET/POST /whatsapp/webhook`.
pub fn whatsapp_router(state: WhatsAppState) -> Router {
    Router::new()
        .route(
            "/whatsapp/webhook",
            get(verify_webhook).post(handle_webhook),
        )
        .with_state(Arc::new(state))
}

/// Run the WhatsApp webhook HTTP server.
pub async fn run_whatsapp_gateway(bind: &str, state: WhatsAppState) -> anyhow::Result<()> {
    if state.app_secret.trim().is_empty() {
        anyhow::bail!(
            "PRIMECORTEX_WHATSAPP_APP_SECRET is unset — refusing to start (webhook HMAC verification is mandatory)"
        );
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("primecortex whatsapp listening on http://{bind}/whatsapp/webhook");
    axum::serve(listener, whatsapp_router(state)).await?;
    Ok(())
}

async fn verify_webhook(
    State(state): State<Arc<WhatsAppState>>,
    Query(q): Query<VerifyQuery>,
) -> (StatusCode, String) {
    let token_ok = q
        .token
        .as_deref()
        .is_some_and(|t| constant_time_eq_str(t, &state.verify_token));
    if q.mode.as_deref() == Some("subscribe") && token_ok {
        (StatusCode::OK, q.challenge.unwrap_or_default())
    } else {
        (StatusCode::FORBIDDEN, "forbidden".into())
    }
}

async fn handle_webhook(
    State(state): State<Arc<WhatsAppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    // App secret is mandatory (enforced at startup): every POST must
    // carry a valid X-Hub-Signature-256 over the raw body.
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("sha256="))
        .unwrap_or("");
    if state.app_secret.is_empty() || !verify_hmac_sha256_hex(&state.app_secret, &body, sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid X-Hub-Signature-256"})),
        );
    }
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid json"})),
        );
    };
    let mut incoming: Vec<(String, String)> = Vec::new();
    if let Some(entries) = payload.get("entry").and_then(serde_json::Value::as_array) {
        for entry in entries {
            if let Some(changes) = entry.get("changes").and_then(serde_json::Value::as_array) {
                for change in changes {
                    if let Some(msgs) = change
                        .pointer("/value/messages")
                        .and_then(serde_json::Value::as_array)
                    {
                        for m in msgs {
                            let from = m
                                .get("from")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            let text = m
                                .pointer("/text/body")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .trim();
                            if !from.is_empty()
                                && !text.is_empty()
                                && state.allowlist.contains(from)
                            {
                                incoming.push((from.to_owned(), text.to_owned()));
                            }
                        }
                    }
                }
            }
        }
    }
    for (from, text) in incoming {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if text.eq_ignore_ascii_case("/new") || text.eq_ignore_ascii_case("/reset") {
                st.driver.reset_session(&from).await;
                let _ = send_whatsapp_reply(&st, &from, "Started a fresh session.").await;
                return;
            }
            let Some(_permit) = st.limits.try_admit(&from).await else {
                return;
            };
            let reply = match st.driver.run_turn(&from, &text).await {
                Ok(r) => r,
                Err(e) => format!("error: {e}"),
            };
            let _ = send_whatsapp_reply(&st, &from, &reply).await;
        });
    }
    (StatusCode::OK, Json(json!({"ok": true})))
}

async fn send_whatsapp_reply(state: &WhatsAppState, to: &str, text: &str) -> anyhow::Result<()> {
    let url = format!(
        "{}/{}/messages",
        state.api_base.trim_end_matches('/'),
        state.phone_number_id
    );
    for chunk in chunk_text(text, WHATSAPP_MAX_CHARS) {
        let _ = state
            .http
            .post(&url)
            .bearer_auth(&state.access_token)
            .json(&json!({
                "messaging_product": "whatsapp",
                "to": to,
                "type": "text",
                "text": {"body": chunk}
            }))
            .send()
            .await?;
    }
    Ok(())
}

/// Build default HTTP client for WhatsApp Cloud API calls.
#[must_use]
pub fn default_whatsapp_http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    struct FakeDriver;
    #[async_trait::async_trait]
    impl GatewayDriver for FakeDriver {
        async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("wa[{channel_key}]: {prompt}"))
        }
        async fn reset_session(&self, _channel_key: &str) {}
    }

    #[tokio::test]
    async fn whatsapp_webhook_verifies_challenge_hmac_and_replies() {
        let sent: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_srv = Arc::clone(&sent);
        let mock_meta = Router::new().route(
            "/12345/messages",
            post(move |Json(body): Json<serde_json::Value>| {
                let sent_srv = Arc::clone(&sent_srv);
                async move {
                    sent_srv.lock().unwrap().push((
                        body["to"].as_str().unwrap_or_default().to_owned(),
                        body["text"]["body"].as_str().unwrap_or_default().to_owned(),
                    ));
                    Json(json!({"messages": [{"id": "wamid.1"}]}))
                }
            }),
        );
        let meta_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let meta_addr = meta_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(meta_listener, mock_meta).await;
        });

        let state = WhatsAppState {
            access_token: "wa-tok".into(),
            phone_number_id: "12345".into(),
            verify_token: "verify-me".into(),
            app_secret: "wa-secret".into(),
            allowlist: crate::gateways::parse_allowlist(Some("49170123456")).unwrap(),
            api_base: format!("http://{meta_addr}"),
            http: default_whatsapp_http(),
            driver: Arc::new(FakeDriver),
            limits: crate::gateways::GatewayLimits::new(),
        };
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(gw_listener, whatsapp_router(state)).await;
        });

        let client = reqwest::Client::new();
        let chal = client
            .get(format!("http://{gw_addr}/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=verify-me&hub.challenge=9988"))
            .send()
            .await
            .unwrap();
        assert_eq!(chal.status(), 200);
        assert_eq!(chal.text().await.unwrap(), "9988");

        let unsigned_body = json!({
            "entry": [{
                "changes": [{
                    "value": {
                        "messages": [{"from": "49170123456", "text": {"body": "unsigned hi"}}]
                    }
                }]
            }]
        })
        .to_string();
        let unsigned = client
            .post(format!("http://{gw_addr}/whatsapp/webhook"))
            .body(unsigned_body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            unsigned.status(),
            401,
            "unsigned WhatsApp webhook POST must be refused (app secret mandatory, C8)"
        );

        let body = json!({
            "entry": [{
                "changes": [{
                    "value": {
                        "messages": [{"from": "49170123456", "text": {"body": "hi wa"}}]
                    }
                }]
            }]
        })
        .to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(b"wa-secret").unwrap();
        mac.update(body.as_bytes());
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let resp = client
            .post(format!("http://{gw_addr}/whatsapp/webhook"))
            .header("x-hub-signature-256", format!("sha256={sig}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let got = sent.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![("49170123456".into(), "wa[49170123456]: hi wa".into())]
        );
    }
}
