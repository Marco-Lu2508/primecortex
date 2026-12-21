//! Live 60-FPS Chrome screencast WebSocket client (`/api/browser/ws/{id}`).
//! Receives binary JPEG frames, decodes them natively to RGBA for GPU texture
//! upload in egui, and forwards real mouse/wheel/keyboard/navigation commands.

use crate::api::mint_ws_ticket;
use crate::types::{AppEvent, BrowserCommand, BrowserFrame, BrowserMeta, DesktopConfig};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn to_ws_url(http_base: &str, path: &str, ticket: Option<&str>) -> Option<String> {
    let mut parsed = url::Url::parse(http_base.trim()).ok()?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss".to_owned(),
        "http" => "ws".to_owned(),
        other => other.to_owned(),
    };
    let _ = parsed.set_scheme(&ws_scheme);
    parsed.set_path(path);
    if let Some(t) = ticket {
        parsed.set_query(Some(&format!("ticket={t}")));
    } else {
        parsed.set_query(None);
    }
    Some(parsed.to_string())
}

pub async fn run_browser_ws(
    cfg: DesktopConfig,
    mut cmd_rx: UnboundedReceiver<BrowserCommand>,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let ticket = mint_ws_ticket(&cfg, "browser").await;
    let path = format!("/api/browser/ws/{}", cfg.browser_id);
    let Some(ws_url) = to_ws_url(&cfg.server_url, &path, ticket.as_deref()) else {
        let _ = tx.send(AppEvent::BrowserError(
            "Invalid server URL for WebSocket".to_owned(),
        ));
        ctx.request_repaint();
        return;
    };

    let Ok(mut req) = ws_url.into_client_request() else {
        let _ = tx.send(AppEvent::BrowserError(
            "Failed to build WS request".to_owned(),
        ));
        ctx.request_repaint();
        return;
    };
    if let Ok(origin_val) = cfg.server_url.trim_end_matches('/').parse() {
        req.headers_mut().insert("origin", origin_val);
    }
    let tok = cfg.bearer_token.trim();
    if !tok.is_empty()
        && ticket.is_none()
        && let Ok(hv) = format!("Bearer {tok}").parse()
    {
        req.headers_mut().insert("authorization", hv);
    }

    let ws_stream = match tokio_tungstenite::connect_async(req).await {
        Ok((s, _)) => s,
        Err(e) => {
            let _ = tx.send(AppEvent::BrowserError(format!(
                "Live browser WS failed: {e}"
            )));
            let _ = tx.send(AppEvent::BrowserConnected(false));
            ctx.request_repaint();
            return;
        }
    };

    let _ = tx.send(AppEvent::BrowserConnected(true));
    ctx.request_repaint();

    let (mut sink, mut stream) = ws_stream.split();
    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                let payload = match cmd {
                    BrowserCommand::Disconnect => break,
                    BrowserCommand::Mouse { kind, x, y, button, buttons, click_count, delta_x, delta_y } => {
                        serde_json::json!({
                            "type": "mouse",
                            "kind": kind,
                            "x": x,
                            "y": y,
                            "button": button,
                            "buttons": buttons,
                            "click_count": click_count,
                            "delta_x": delta_x,
                            "delta_y": delta_y,
                            "modifiers": 0,
                        })
                    }
                    BrowserCommand::Key { kind, key, text, modifiers } => {
                        serde_json::json!({
                            "type": "key",
                            "kind": kind,
                            "key": key,
                            "text": text,
                            "modifiers": modifiers,
                        })
                    }
                    BrowserCommand::InsertText(text) => {
                        serde_json::json!({ "type": "insert_text", "text": text })
                    }
                    BrowserCommand::Navigate(url) => {
                        serde_json::json!({ "type": "navigate", "url": url })
                    }
                    BrowserCommand::Action(action) => {
                        serde_json::json!({ "type": "action", "action": action })
                    }
                    BrowserCommand::Resize { width, height, dpr } => {
                        serde_json::json!({ "type": "resize", "width": width, "height": height, "dpr": dpr })
                    }
                };
                if sink.send(Message::Text(payload.to_string().into())).await.is_err() {
                    break;
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Ok(img) = image::load_from_memory(&bytes) {
                            let rgba = img.to_rgba8();
                            let w = rgba.width() as usize;
                            let h = rgba.height() as usize;
                            let _ = tx.send(AppEvent::BrowserFrame(BrowserFrame {
                                rgba: rgba.into_raw(),
                                width: w,
                                height: h,
                            }));
                            ctx.request_repaint();
                        }
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt)
                            && v.get("type").and_then(|x| x.as_str()) == Some("meta") {
                                let m = v.get("meta").cloned().unwrap_or_default();
                                let meta = BrowserMeta {
                                    url: m.get("url").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
                                    title: m.get("title").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
                                    width: m.get("width").and_then(|x| x.as_u64()).unwrap_or(1280) as u32,
                                    height: m.get("height").and_then(|x| x.as_u64()).unwrap_or(800) as u32,
                                };
                                let _ = tx.send(AppEvent::BrowserMeta(meta));
                                ctx.request_repaint();
                            }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }

    let _ = tx.send(AppEvent::BrowserConnected(false));
    ctx.request_repaint();
}
