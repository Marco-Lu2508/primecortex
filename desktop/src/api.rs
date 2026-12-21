//! Async HTTP + SSE client talking to the local/remote PrimeCortex daemon.

use crate::types::{AppEvent, ChatItem, ChatRole, DesktopConfig, SessionSummary, ToolCard};
use futures_util::StreamExt;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

fn base(cfg: &DesktopConfig) -> String {
    cfg.server_url.trim().trim_end_matches('/').to_owned()
}

fn client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .unwrap_or_default()
}

fn apply_auth(req: reqwest::RequestBuilder, cfg: &DesktopConfig) -> reqwest::RequestBuilder {
    let tok = cfg.bearer_token.trim();
    if tok.is_empty() {
        req
    } else {
        req.bearer_auth(tok)
    }
}

pub async fn fetch_health(cfg: DesktopConfig, tx: UnboundedSender<AppEvent>, ctx: egui::Context) {
    let url = format!("{}/health", base(&cfg));
    match client(5).get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            let _ = tx.send(AppEvent::Health {
                ok: v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true),
                provider: v
                    .get("provider")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown")
                    .to_owned(),
                model: v
                    .get("model")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown")
                    .to_owned(),
                token_required: v
                    .get("token_required")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                error: None,
            });
        }
        Ok(resp) => {
            let _ = tx.send(AppEvent::Health {
                ok: false,
                provider: String::new(),
                model: String::new(),
                token_required: false,
                error: Some(format!("HTTP {}", resp.status())),
            });
        }
        Err(e) => {
            let _ = tx.send(AppEvent::Health {
                ok: false,
                provider: String::new(),
                model: String::new(),
                token_required: false,
                error: Some(e.to_string()),
            });
        }
    }
    ctx.request_repaint();
}

pub async fn fetch_sessions(cfg: DesktopConfig, tx: UnboundedSender<AppEvent>, ctx: egui::Context) {
    let url = format!("{}/api/sessions", base(&cfg));
    if let Ok(resp) = apply_auth(client(10).get(&url), &cfg).send().await
        && let Ok(v) = resp.json::<serde_json::Value>().await
    {
        let arr = v
            .get("sessions")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| v.as_array().cloned())
            .unwrap_or_default();
        let list = arr
            .into_iter()
            .filter_map(|s| {
                let id = s.get("id")?.as_str()?.to_owned();
                let title = s
                    .get("title")
                    .and_then(|x| x.as_str())
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or("New Chat")
                    .to_owned();
                let updated_at = s
                    .get("updated_at")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let message_count =
                    s.get("message_count").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                Some(SessionSummary {
                    id,
                    title,
                    updated_at,
                    message_count,
                })
            })
            .collect();
        let _ = tx.send(AppEvent::Sessions(list));
        ctx.request_repaint();
    }
}

pub async fn create_session(cfg: DesktopConfig, tx: UnboundedSender<AppEvent>, ctx: egui::Context) {
    let url = format!("{}/api/sessions", base(&cfg));
    match apply_auth(client(10).post(&url).json(&serde_json::json!({})), &cfg)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(v) = resp.json::<serde_json::Value>().await
                && let Some(id) = v
                    .get("id")
                    .or_else(|| v.pointer("/session/id"))
                    .and_then(|x| x.as_str())
            {
                let title = v
                    .get("title")
                    .or_else(|| v.pointer("/session/title"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("New Chat")
                    .to_owned();
                let _ = tx.send(AppEvent::SessionCreated {
                    id: id.to_owned(),
                    title,
                });
                let _ = fetch_sessions(cfg, tx, ctx).await;
                return;
            }
        }
        Ok(resp) => {
            let _ = tx.send(AppEvent::Toast(format!(
                "Could not create session: HTTP {}",
                resp.status()
            )));
        }
        Err(e) => {
            let _ = tx.send(AppEvent::Toast(format!("Create session failed: {e}")));
        }
    }
    ctx.request_repaint();
}

pub async fn load_session(
    cfg: DesktopConfig,
    id: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/sessions/{id}", base(&cfg));
    if let Ok(resp) = apply_auth(client(15).get(&url), &cfg).send().await
        && let Ok(v) = resp.json::<serde_json::Value>().await
    {
        let title = v
            .pointer("/session/title")
            .or_else(|| v.get("title"))
            .and_then(|x| x.as_str())
            .unwrap_or("Chat")
            .to_owned();
        let msgs = v
            .pointer("/session/messages")
            .or_else(|| v.get("messages"))
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        let mut items = Vec::new();
        for m in msgs {
            let role_str = m.get("role").and_then(|x| x.as_str()).unwrap_or("");
            let role = match role_str {
                "user" => ChatRole::User,
                "assistant" => ChatRole::Assistant,
                _ => continue,
            };
            let mut text = String::new();
            let mut thinking = String::new();
            let mut tools = Vec::new();
            if let Some(s) = m.get("content").and_then(|x| x.as_str()) {
                text.push_str(s);
            } else if let Some(parts) = m.get("content").and_then(|x| x.as_array()) {
                for p in parts {
                    match p.get("type").and_then(|x| x.as_str()) {
                        Some("text") => {
                            if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                                text.push_str(t);
                            }
                        }
                        Some("thinking") => {
                            if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                                thinking.push_str(t);
                            }
                        }
                        Some("tool_call") => {
                            let name = p
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("tool")
                                .to_owned();
                            let args = p
                                .get("arguments")
                                .map(|x| x.to_string())
                                .unwrap_or_default();
                            tools.push(ToolCard {
                                tool: name,
                                arguments: args,
                                finished: true,
                                is_error: false,
                                preview: String::new(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            if text.is_empty() && thinking.is_empty() && tools.is_empty() {
                continue;
            }
            items.push(ChatItem {
                role,
                text,
                thinking,
                tools,
                approval: None,
                show_thinking: false,
            });
        }
        let _ = tx.send(AppEvent::SessionLoaded { id, title, items });
        ctx.request_repaint();
    }
}

pub async fn delete_session(
    cfg: DesktopConfig,
    id: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/sessions/{id}", base(&cfg));
    if apply_auth(client(10).delete(&url), &cfg)
        .send()
        .await
        .is_ok()
    {
        let _ = tx.send(AppEvent::SessionDeleted(id));
        let _ = fetch_sessions(cfg, tx, ctx).await;
    }
}

pub async fn send_chat_turn(
    cfg: DesktopConfig,
    session_id: String,
    text: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/sessions/{session_id}/chat", base(&cfg));
    let body = serde_json::json!({ "text": text });
    let resp = match apply_auth(client(600).post(&url).json(&body), &cfg)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(AppEvent::StreamError(e.to_string()));
            ctx.request_repaint();
            return;
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let detail = resp.text().await.unwrap_or_default();
        let _ = tx.send(AppEvent::StreamError(format!("HTTP {status}: {detail}")));
        ctx.request_repaint();
        return;
    }

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break };
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(idx) = buf.find("\n\n") {
            let raw_frame = buf[..idx].to_owned();
            buf = buf[idx + 2..].to_owned();
            let mut event_name = String::new();
            let mut data_buf = String::new();
            for line in raw_frame.lines() {
                if let Some(ev) = line.strip_prefix("event:") {
                    event_name = ev.trim().to_owned();
                } else if let Some(d) = line.strip_prefix("data:") {
                    data_buf.push_str(d.trim());
                }
            }
            if data_buf.is_empty() {
                continue;
            }
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&data_buf) else {
                continue;
            };
            match event_name.as_str() {
                "text_delta" => {
                    if let Some(t) = payload.get("text").and_then(|x| x.as_str()) {
                        let _ = tx.send(AppEvent::StreamTextDelta(t.to_owned()));
                    }
                }
                "thinking_delta" => {
                    if let Some(t) = payload.get("text").and_then(|x| x.as_str()) {
                        let _ = tx.send(AppEvent::StreamThinkingDelta(t.to_owned()));
                    }
                }
                "tool_started" => {
                    let tool = payload
                        .get("tool")
                        .and_then(|x| x.as_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let arguments = payload
                        .get("arguments")
                        .map(|x| x.to_string())
                        .unwrap_or_default();
                    let _ = tx.send(AppEvent::StreamToolStarted { tool, arguments });
                }
                "tool_finished" => {
                    let tool = payload
                        .get("tool")
                        .and_then(|x| x.as_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let is_error = payload
                        .get("is_error")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let _ = tx.send(AppEvent::StreamToolFinished { tool, is_error });
                }
                "tool_result" => {
                    let tool = payload
                        .get("tool")
                        .and_then(|x| x.as_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let is_error = payload
                        .get("is_error")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let preview = payload
                        .get("preview")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let _ = tx.send(AppEvent::StreamToolResult {
                        tool,
                        is_error,
                        preview,
                    });
                }
                "approval_requested" => {
                    let approval_id = payload
                        .get("approval_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let tool = payload
                        .get("tool")
                        .and_then(|x| x.as_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let arguments = payload
                        .get("arguments")
                        .map(|x| x.to_string())
                        .unwrap_or_default();
                    let _ = tx.send(AppEvent::StreamApproval {
                        approval_id,
                        tool,
                        arguments,
                    });
                }
                "done" => {
                    let stop_reason = payload
                        .get("stop_reason")
                        .and_then(|x| x.as_str())
                        .unwrap_or("completed")
                        .to_owned();
                    let prompt_tokens = payload
                        .get("prompt_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let completion_tokens = payload
                        .get("completion_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let _ = tx.send(AppEvent::StreamDone {
                        stop_reason,
                        prompt_tokens,
                        completion_tokens,
                    });
                }
                "error" => {
                    let msg = payload
                        .get("message")
                        .and_then(|x| x.as_str())
                        .unwrap_or("stream error")
                        .to_owned();
                    let _ = tx.send(AppEvent::StreamError(msg));
                }
                _ => {}
            }
            ctx.request_repaint();
        }
    }
    let _ = fetch_sessions(cfg, tx, ctx).await;
}

pub async fn cancel_turn(cfg: DesktopConfig, session_id: String) {
    let url = format!("{}/api/sessions/{session_id}/cancel", base(&cfg));
    let _ = apply_auth(client(5).post(&url), &cfg).send().await;
}

pub async fn answer_approval(
    cfg: DesktopConfig,
    session_id: String,
    approval_id: String,
    approved: bool,
    remember: bool,
) {
    let url = format!("{}/api/sessions/{session_id}/approve", base(&cfg));
    let body = serde_json::json!({
        "approval_id": approval_id,
        "approved": approved,
        "remember": remember,
    });
    let _ = apply_auth(client(5).post(&url).json(&body), &cfg)
        .send()
        .await;
}

pub async fn fetch_browser_status(
    cfg: DesktopConfig,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/browser/sessions", base(&cfg));
    match apply_auth(client(10).get(&url), &cfg).send().await {
        Ok(resp) if resp.status().is_success() => {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            let available = v
                .get("available")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let running = v
                .get("sessions")
                .and_then(|x| x.as_array())
                .is_some_and(|a| {
                    a.iter().any(|s| {
                        s.get("id").and_then(|x| x.as_str()) == Some(cfg.browser_id.as_str())
                    })
                });
            let msg = if available {
                if running {
                    "Live Chrome session active".to_owned()
                } else {
                    "Chrome ready — click Start Browser".to_owned()
                }
            } else {
                "Chromium/Chrome not detected on backend host".to_owned()
            };
            let _ = tx.send(AppEvent::BrowserStatus {
                available,
                running,
                message: msg,
            });
        }
        Ok(resp) => {
            let _ = tx.send(AppEvent::BrowserError(format!(
                "Browser status HTTP {}",
                resp.status()
            )));
        }
        Err(e) => {
            let _ = tx.send(AppEvent::BrowserError(e.to_string()));
        }
    }
    ctx.request_repaint();
}

pub async fn open_browser(
    cfg: DesktopConfig,
    initial_url: String,
    width: u32,
    height: u32,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) -> bool {
    let url = format!("{}/api/browser/open", base(&cfg));
    let body = serde_json::json!({
        "id": cfg.browser_id,
        "url": initial_url,
        "width": width,
        "height": height,
    });
    match apply_auth(client(30).post(&url).json(&body), &cfg)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let _ = tx.send(AppEvent::BrowserStatus {
                available: true,
                running: true,
                message: "Live Chrome session active".to_owned(),
            });
            ctx.request_repaint();
            true
        }
        Ok(resp) => {
            let txt = resp.text().await.unwrap_or_default();
            let _ = tx.send(AppEvent::BrowserError(format!(
                "Open browser failed: {txt}"
            )));
            ctx.request_repaint();
            false
        }
        Err(e) => {
            let _ = tx.send(AppEvent::BrowserError(format!("Open browser failed: {e}")));
            ctx.request_repaint();
            false
        }
    }
}

pub async fn mint_ws_ticket(cfg: &DesktopConfig, scope: &str) -> Option<String> {
    let url = format!("{}/api/ws-ticket", base(cfg));
    let resp = apply_auth(
        client(5)
            .post(&url)
            .json(&serde_json::json!({ "scope": scope })),
        cfg,
    )
    .send()
    .await
    .ok()?;
    let v: serde_json::Value = resp.json().await.ok()?;
    v.get("ticket")
        .and_then(|x| x.as_str())
        .map(|s| s.to_owned())
}

pub async fn fetch_panel_data(
    cfg: DesktopConfig,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let b = base(&cfg);
    let c = client(10);
    let get = |path: &str| {
        let url = format!("{b}{path}");
        let req = apply_auth(c.get(url), &cfg);
        async move {
            match req.send().await {
                Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok(),
                _ => None,
            }
        }
    };
    if let Some(v) = get("/api/loops").await {
        let _ = tx.send(AppEvent::Loops(v));
    }
    if let Some(v) = get("/api/dlq").await {
        let _ = tx.send(AppEvent::Dlq(v));
    }
    if let Some(v) = get("/api/control-plane").await {
        let _ = tx.send(AppEvent::ControlPlane(v));
    }
    if let Some(v) = get("/api/audit/verify").await {
        let _ = tx.send(AppEvent::AuditVerify(v));
    }
    if let Some(v) = get("/api/providers?configured=true").await {
        let list = v
            .get("providers")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        let _ = tx.send(AppEvent::Providers(list));
    }
    if let Some(v) = get("/api/mcp").await {
        let list = v
            .get("servers")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        let _ = tx.send(AppEvent::McpServers(list));
    }
    if let Some(v) = get("/api/skills").await {
        let list = v
            .get("skills")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| v.as_array().cloned())
            .unwrap_or_default();
        let _ = tx.send(AppEvent::Skills(list));
    }
    if let Some(v) = get("/api/tools").await {
        let list = v
            .get("tools")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_owned()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let _ = tx.send(AppEvent::Tools(list));
    }
    if let Some(v) = get("/api/contacts").await {
        let list = v
            .get("contacts")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| v.as_array().cloned())
            .unwrap_or_default();
        let _ = tx.send(AppEvent::Contacts(list));
    }
    if let Some(v) = get("/api/v2/tasks").await {
        let list = v
            .get("tasks")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| v.as_array().cloned())
            .unwrap_or_default();
        let _ = tx.send(AppEvent::Tasks(list));
    }
    ctx.request_repaint();
}

pub async fn add_contact(
    cfg: DesktopConfig,
    name: String,
    address: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/contacts", base(&cfg));
    let id = format!(
        "c-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    let body = serde_json::json!({ "id": id, "name": name, "address": address });
    let _ = apply_auth(client(10).post(&url).json(&body), &cfg)
        .send()
        .await;
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn delete_contact(
    cfg: DesktopConfig,
    id: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/contacts/{id}", base(&cfg));
    let _ = apply_auth(client(10).delete(&url), &cfg).send().await;
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn enqueue_task(
    cfg: DesktopConfig,
    title: String,
    description: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/v2/tasks", base(&cfg));
    let body = serde_json::json!({ "title": title, "description": description });
    let _ = apply_auth(client(10).post(&url).json(&body), &cfg)
        .send()
        .await;
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn complete_task(
    cfg: DesktopConfig,
    id: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/v2/tasks/{id}/complete", base(&cfg));
    let _ = apply_auth(
        client(10)
            .post(&url)
            .json(&serde_json::json!({ "summary": "completed from desktop" })),
        &cfg,
    )
    .send()
    .await;
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn retry_dlq(
    cfg: DesktopConfig,
    key: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/dlq/{key}/retry", base(&cfg));
    match apply_auth(client(10).post(&url), &cfg).send().await {
        Ok(r) if r.status().is_success() => {
            let _ = tx.send(AppEvent::Toast(format!("Retried DLQ entry `{key}`.")));
        }
        Ok(r) => {
            let _ = tx.send(AppEvent::Toast(format!("DLQ retry HTTP {}", r.status())));
        }
        Err(e) => {
            let _ = tx.send(AppEvent::Toast(format!("DLQ retry failed: {e}")));
        }
    }
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn set_loop_status(
    cfg: DesktopConfig,
    id: String,
    status: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/loops/{id}/status", base(&cfg));
    let _ = apply_auth(
        client(10)
            .post(&url)
            .json(&serde_json::json!({ "status": status })),
        &cfg,
    )
    .send()
    .await;
    fetch_panel_data(cfg, tx, ctx).await;
}

pub async fn run_dlp_scan(
    cfg: DesktopConfig,
    text: String,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/v2/dlp/scan", base(&cfg));
    if let Ok(r) = apply_auth(
        client(10)
            .post(&url)
            .json(&serde_json::json!({ "text": text })),
        &cfg,
    )
    .send()
    .await
        && let Ok(v) = r.json::<serde_json::Value>().await
    {
        let _ = tx.send(AppEvent::DlpResult(v));
    }
    ctx.request_repaint();
}

pub async fn run_meeting_extract(
    cfg: DesktopConfig,
    transcript: String,
    persist_loops: bool,
    tx: UnboundedSender<AppEvent>,
    ctx: egui::Context,
) {
    let url = format!("{}/api/v2/meetings/extract", base(&cfg));
    let body = serde_json::json!({
        "meeting_id": format!("desktop-{}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()),
        "transcript": transcript,
        "persist_loops": persist_loops,
    });
    if let Ok(r) = apply_auth(client(15).post(&url).json(&body), &cfg)
        .send()
        .await
        && let Ok(v) = r.json::<serde_json::Value>().await
    {
        let _ = tx.send(AppEvent::MeetingResult(v));
    }
    if persist_loops {
        fetch_panel_data(cfg, tx, ctx).await;
    } else {
        ctx.request_repaint();
    }
}
