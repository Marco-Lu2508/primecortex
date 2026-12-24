//! Native Discord Gateway v10 WebSocket + REST bot adapter (`primecortex discord`).

use super::{Allowlist, GatewayDriver, GatewayLimits, chunk_text};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Discord single-message character limit.
pub const DISCORD_MAX_CHARS: usize = 2000;
/// Default Discord Gateway WebSocket URL.
pub const DEFAULT_DISCORD_WS: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
/// Default Discord REST API base URL.
pub const DEFAULT_DISCORD_API: &str = "https://discord.com/api/v10";

/// Configuration for `primecortex discord`.
#[derive(Debug, Clone)]
pub struct DiscordConfig {
    /// Bot token (`PRIMECORTEX_DISCORD_BOT_TOKEN`).
    pub token: String,
    /// Allowed channel IDs (`PRIMECORTEX_DISCORD_ALLOWED_CHANNELS`).
    pub allowlist: Allowlist,
    /// Optional per-user allowlist (`PRIMECORTEX_DISCORD_ALLOWED_USERS`);
    /// when set, the message author's id must also be listed.
    pub user_allowlist: Option<Allowlist>,
    /// Gateway WebSocket URL.
    pub ws_url: String,
    /// REST API base URL.
    pub api_base: String,
    /// Optional cap on handled events (tests).
    pub max_events: u64,
    /// Per-sender rate + global concurrency limits.
    pub limits: GatewayLimits,
}

/// Run the Discord Gateway v10 loop until `max_events` is reached or cancelled.
pub async fn run_discord_gateway(
    cfg: DiscordConfig,
    driver: Arc<dyn GatewayDriver>,
) -> anyhow::Result<()> {
    primecortex_provider::tls::choose_tls();
    let (ws, _) = tokio_tungstenite::connect_async(&cfg.ws_url)
        .await
        .map_err(|e| anyhow::anyhow!("discord ws connect: {e}"))?;
    let (mut write, mut read) = ws.split();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let mut bot_user_id: Option<String> = None;
    let mut handled: u64 = 0;

    // Wait for Hello (op 10) or process messages directly.
    let mut hb_interval_ms: u64 = 41_250;
    let mut identified = false;
    let mut next_hb = tokio::time::Instant::now() + Duration::from_millis(hb_interval_ms);

    loop {
        if handled >= cfg.max_events {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(next_hb), if identified => {
                let hb = json!({"op": 1, "d": null}).to_string();
                let _ = write.send(Message::Text(hb.into())).await;
                next_hb = tokio::time::Instant::now() + Duration::from_millis(hb_interval_ms);
            }
            msg = read.next() => {
                let Some(Ok(frame)) = msg else { break; };
                let Message::Text(text) = frame else { continue; };
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(text.as_ref()) else {
                    continue;
                };
                let op = payload.get("op").and_then(serde_json::Value::as_i64).unwrap_or(-1);
                match op {
                    10 => {
                        if let Some(ms) = payload.pointer("/d/heartbeat_interval").and_then(serde_json::Value::as_u64) {
                            hb_interval_ms = ms.max(100);
                            next_hb = tokio::time::Instant::now() + Duration::from_millis(hb_interval_ms);
                        }
                        if !identified {
                            let identify = json!({
                                "op": 2,
                                "d": {
                                    "token": cfg.token,
                                    "intents": (1 << 9) | (1 << 12) | (1 << 15),
                                    "properties": {
                                        "os": std::env::consts::OS,
                                        "browser": "primecortex",
                                        "device": "primecortex"
                                    }
                                }
                            });
                            write.send(Message::Text(identify.to_string().into())).await?;
                            identified = true;
                        }
                    }
                    0 => {
                        let event_name = payload.get("t").and_then(serde_json::Value::as_str).unwrap_or("");
                        if event_name == "READY" {
                            bot_user_id = payload.pointer("/d/user/id").and_then(serde_json::Value::as_str).map(ToOwned::to_owned);
                            continue;
                        }
                        if event_name != "MESSAGE_CREATE" {
                            continue;
                        }
                        let Some(d) = payload.get("d") else { continue; };
                        if d.pointer("/author/bot").and_then(serde_json::Value::as_bool) == Some(true) {
                            continue;
                        }
                        let channel_id = d.get("channel_id").and_then(serde_json::Value::as_str).unwrap_or("");
                        if channel_id.is_empty() || !cfg.allowlist.contains(channel_id) {
                            continue;
                        }
                        let author_id = d
                            .pointer("/author/id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if let Some(users) = &cfg.user_allowlist
                            && !users.contains(&author_id)
                        {
                            continue;
                        }
                        // One session per (channel, user).
                        let session_key = if author_id.is_empty() {
                            channel_id.to_owned()
                        } else {
                            format!("{channel_id}:{author_id}")
                        };
                        let raw_content = d.get("content").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                        if raw_content.is_empty() {
                            continue;
                        }
                        let cleaned = strip_bot_mention(raw_content, bot_user_id.as_deref());
                        if cleaned.eq_ignore_ascii_case("/new") || cleaned.eq_ignore_ascii_case("/reset") {
                            driver.reset_session(&session_key).await;
                            send_discord_chunks(&http, &cfg.api_base, &cfg.token, channel_id, "Started a fresh session.").await?;
                            handled += 1;
                            continue;
                        }
                        let rate_key = if author_id.is_empty() {
                            session_key.clone()
                        } else {
                            author_id.clone()
                        };
                        let Some(_permit) = cfg.limits.try_admit(&rate_key).await else {
                            continue;
                        };
                        let reply = match driver.run_turn(&session_key, &cleaned).await {
                            Ok(r) => r,
                            Err(e) => format!("error: {e}"),
                        };
                        send_discord_chunks(&http, &cfg.api_base, &cfg.token, channel_id, &reply).await?;
                        handled += 1;
                    }
                    1 => {
                        let hb = json!({"op": 1, "d": null}).to_string();
                        let _ = write.send(Message::Text(hb.into())).await;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn strip_bot_mention(text: &str, bot_id: Option<&str>) -> String {
    let mut out = text.to_owned();
    if let Some(id) = bot_id {
        out = out
            .replace(&format!("<@{id}>"), "")
            .replace(&format!("<@!{id}>"), "");
    }
    out.trim().to_owned()
}

async fn send_discord_chunks(
    http: &reqwest::Client,
    api_base: &str,
    token: &str,
    channel_id: &str,
    text: &str,
) -> anyhow::Result<()> {
    let url = format!(
        "{}/channels/{channel_id}/messages",
        api_base.trim_end_matches('/')
    );
    for chunk in chunk_text(text, DISCORD_MAX_CHARS) {
        let resp = http
            .post(&url)
            .header("Authorization", format!("Bot {token}"))
            .json(&json!({"content": chunk}))
            .send()
            .await?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("discord sendMessage HTTP {code}: {body}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Path, routing::post};
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    struct FakeDriver;
    #[async_trait::async_trait]
    impl GatewayDriver for FakeDriver {
        async fn run_turn(&self, channel_key: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("echo[{channel_key}]: {prompt}"))
        }
        async fn reset_session(&self, _channel_key: &str) {}
    }

    #[tokio::test]
    async fn discord_gateway_handles_hello_identify_and_message_create() {
        let posted: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_srv = Arc::clone(&posted);
        let app = Router::new().route(
            "/channels/{id}/messages",
            post(
                move |Path(id): Path<String>, Json(body): Json<serde_json::Value>| {
                    let posted_srv = Arc::clone(&posted_srv);
                    async move {
                        posted_srv
                            .lock()
                            .unwrap()
                            .push((id, body["content"].as_str().unwrap_or_default().to_owned()));
                        Json(json!({"id": "msg-1"}))
                    }
                },
            ),
        );
        let http_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let http_addr = http_listener.local_addr().expect("http addr");
        tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_addr = ws_listener.local_addr().expect("ws addr");
        tokio::spawn(async move {
            if let Ok((stream, _)) = ws_listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = ws
                    .send(Message::Text(
                        json!({"op": 10, "d": {"heartbeat_interval": 60000}})
                            .to_string()
                            .into(),
                    ))
                    .await;
                if let Some(Ok(Message::Text(_identify))) = ws.next().await {
                    let _ = ws
                        .send(Message::Text(
                            json!({"op": 0, "t": "READY", "d": {"user": {"id": "bot1"}}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = ws
                        .send(Message::Text(
                            json!({
                                "op": 0,
                                "t": "MESSAGE_CREATE",
                                "d": {
                                    "channel_id": "chan-42",
                                    "author": {"id": "u1", "bot": false},
                                    "content": "<@bot1> hello discord"
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
            }
        });

        let cfg = DiscordConfig {
            token: "fake-discord-token".into(),
            allowlist: crate::gateways::parse_allowlist(Some("chan-42")).unwrap(),
            user_allowlist: None,
            ws_url: format!("ws://{ws_addr}"),
            api_base: format!("http://{http_addr}"),
            max_events: 1,
            limits: crate::gateways::GatewayLimits::new(),
        };
        run_discord_gateway(cfg, Arc::new(FakeDriver))
            .await
            .expect("discord gateway");
        let got = posted.lock().unwrap().clone();
        // Session key is (channel, user); the fake payload carries
        // author u1, so the driver key — and its echo — include it.
        assert_eq!(
            got,
            vec![("chan-42".into(), "echo[chan-42:u1]: hello discord".into())]
        );
    }
}
