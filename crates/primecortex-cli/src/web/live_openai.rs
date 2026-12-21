//! Live OpenAI Realtime WebSocket relay (`/api/live/openai/ws`) complementing
//! Gemini Live (`/api/live/ws`) under `PerceptionMode::RealtimeLive`.
//!
//! Uses `validate_ws_origin`, `AirGapPolicy`, and `openai_realtime` protocol
//! helpers so Skydive-style realtime voice works across both Google and OpenAI.

use super::{WebState, validate_ws_origin};
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use primecortex_provider::airgap::AirGapPolicy;
use primecortex_provider::openai_realtime::{
    DEFAULT_OPENAI_REALTIME_BASE, build_realtime_ws_url, cancel_response_event,
    parse_realtime_event, session_update_event,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

#[derive(Debug, Deserialize)]
pub(super) struct OpenAiRealtimeQuery {
    model: Option<String>,
    voice: Option<String>,
}

fn airgap_enabled() -> bool {
    std::env::var("PRIMECORTEX_AIR_GAPPED")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
}

pub(super) fn openai_realtime_api_key() -> Option<String> {
    std::env::var("OPENAI_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(super) async fn ws_openai_realtime_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<OpenAiRealtimeQuery>,
) -> Response {
    if validate_ws_origin(&state, &headers).await.is_err() {
        return (StatusCode::FORBIDDEN, "cross-origin websocket rejected").into_response();
    }
    let Some(api_key) = openai_realtime_api_key() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OPENAI_API_KEY is not configured for OpenAI Realtime",
        )
            .into_response();
    };
    let model = q
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gpt-realtime-preview")
        .to_owned();
    let voice = q
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("alloy")
        .to_owned();
    let url = match build_realtime_ws_url(
        DEFAULT_OPENAI_REALTIME_BASE,
        &model,
        AirGapPolicy {
            enabled: airgap_enabled(),
        },
    ) {
        Ok(u) => u,
        Err(e) => return (StatusCode::FORBIDDEN, e.to_string()).into_response(),
    };
    ws.on_upgrade(move |socket| relay_openai_realtime(socket, url, api_key, voice))
}

async fn relay_openai_realtime(mut client: WebSocket, url: String, api_key: String, voice: String) {
    let Ok(mut req) = url.into_client_request() else {
        let _ = client
            .send(AxumWsMsg::Text(
                r#"{"type":"error","message":"invalid realtime request"}"#.into(),
            ))
            .await;
        return;
    };
    let Ok(hv) = format!("Bearer {api_key}").parse() else {
        let _ = client
            .send(AxumWsMsg::Text(
                r#"{"type":"error","message":"invalid OPENAI_API_KEY header value"}"#.into(),
            ))
            .await;
        return;
    };
    req.headers_mut().insert("authorization", hv);
    if let Ok(beta) = "realtime=v1".parse() {
        req.headers_mut().insert("openai-beta", beta);
    }
    let Ok((upstream, _)) = tokio_tungstenite::connect_async(req).await else {
        let _ = client
            .send(AxumWsMsg::Text(
                r#"{"type":"error","message":"failed to connect to OpenAI Realtime upstream"}"#
                    .into(),
            ))
            .await;
        return;
    };
    let (mut up_tx, mut up_rx) = upstream.split();
    let init = session_update_event("You are a concise, helpful realtime assistant.", &voice);
    let _ = up_tx
        .send(TungsteniteMsg::Text(init.to_string().into()))
        .await;

    const MAX_RELAY_BYTES: usize = 256 * 1024;
    const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
    loop {
        tokio::select! {
            c_msg = tokio::time::timeout(IDLE_TIMEOUT, client.recv()) => match c_msg {
                Ok(Some(Ok(AxumWsMsg::Text(txt)))) => {
                    let s = txt.to_string();
                    if s.len() > MAX_RELAY_BYTES {
                        let _ = client.send(AxumWsMsg::Text(r#"{"type":"error","message":"message exceeds 256 KiB cap"}"#.into())).await;
                        break;
                    }
                    if s.trim() == r#"{"type":"barge_in"}"# {
                        let cancel = cancel_response_event().to_string();
                        if up_tx.send(TungsteniteMsg::Text(cancel.into())).await.is_err() {
                            break;
                        }
                    } else if up_tx.send(TungsteniteMsg::Text(s.into())).await.is_err() {
                        break;
                    }
                }
                Ok(Some(Ok(AxumWsMsg::Close(_)))) | Ok(None) | Err(_) => break,
                _ => {}
            },
            u_msg = tokio::time::timeout(IDLE_TIMEOUT, up_rx.next()) => match u_msg {
                Ok(Some(Ok(TungsteniteMsg::Text(txt)))) => {
                    let raw = txt.to_string();
                    let out = parse_realtime_event(&raw)
                        .and_then(|ev| serde_json::to_string(&ev).ok())
                        .unwrap_or(raw);
                    if client.send(AxumWsMsg::Text(out.into())).await.is_err() {
                        break;
                    }
                }
                Ok(Some(Ok(TungsteniteMsg::Close(_)))) | Ok(None) | Err(_) => break,
                _ => {}
            }
        }
    }
}
