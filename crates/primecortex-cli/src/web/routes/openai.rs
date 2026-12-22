//! OpenAI-compatible API handlers (`/v1/models`,
//! `/v1/chat/completions`).

use super::*;

// ---------------------------------------------------------------------------
// OpenAI-compatible API (/v1/models, /v1/chat/completions)
// ---------------------------------------------------------------------------

pub(crate) async fn openai_models(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "object": "list",
        "data": [{
            "id": state.model,
            "object": "model",
            "created": 0,
            "owned_by": state.provider_slug,
        }],
    }))
}

#[derive(Deserialize)]
pub(crate) struct OpenAiMessage {
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) content: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct OpenAiChatBody {
    #[serde(default)]
    pub(crate) model: Option<String>,
    pub(crate) messages: Vec<OpenAiMessage>,
    #[serde(default)]
    pub(crate) stream: Option<bool>,
}

pub(crate) fn message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub(crate) fn openai_to_history(messages: &[OpenAiMessage]) -> (Vec<Message>, String) {
    let mut history: Vec<Message> = Vec::new();
    let mut last_user = String::new();
    for m in messages {
        let text = message_text(&m.content);
        match m.role.as_str() {
            "system" => history.push(Message::system(text)),
            "assistant" => history.push(Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text { text }],
            }),
            _ => {
                last_user = text.clone();
                history.push(Message::user(text));
            }
        }
    }
    (history, last_user)
}

pub(crate) fn chunk_json(
    model: &str,
    delta: serde_json::Value,
    finish: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-primecortex",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }],
    })
}

pub(crate) async fn openai_chat_completions(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenAiChatBody>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    if body.messages.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "messages must not be empty",
        ));
    }
    let model = body
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.model.clone());
    let (mut history, last_user) = openai_to_history(&body.messages);
    if last_user.trim().is_empty() && history.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "no user message"));
    }
    // The OpenAI surface is stateless per request: run the turn on
    // the supplied history (minus the trailing user message, which
    // run_turn appends itself) against an ephemeral session id.
    let prompt = history
        .pop()
        .map(|m| m.plain_text())
        .unwrap_or_else(|| last_user.clone());
    // WEB-6: per-request ephemeral session (the nil id conflated
    // concurrent turns), bounded concurrency, an approval hub
    // whose unanswerable asks time out (deny), and the same
    // idle/absolute watchdog as the chat surface.
    let session_id = SessionId::new_v4();
    let permit = state
        .stateless_turn_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            err_json(
                StatusCode::TOO_MANY_REQUESTS,
                "too many concurrent stateless turns — retry shortly",
            )
        })?;
    let approvals = ephemeral_approvals(&state);
    let approvals_watch = Arc::clone(&approvals);
    let (tx, mut rx) = mpsc::channel::<TurnUiEvent>(64);
    let (out_tx, out_rx) = mpsc::channel::<TurnUiEvent>(64);
    let (tap_tx, tap_rx) = mpsc::channel::<TurnUiEvent>(64);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let _ = tap_tx.try_send(ev.clone());
            let _ = out_tx.send(ev).await;
        }
    });
    let runner = state.runner.clone();
    let cwd = state.cwd.clone();
    let stream_flag = body.stream.unwrap_or(false);
    let model_for_stream = model.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let mut hist = history;
        let turn_fut = runner.run_turn(
            session_id,
            &mut hist,
            prompt,
            tx.clone(),
            approvals,
            &cwd,
            false,
        );
        let result = run_turn_watched(turn_fut, tap_rx, &approvals_watch, session_id).await;
        match result {
            Ok(outcome) => {
                let stop_reason = outcome.stop_reason().to_owned();
                let _ = tx
                    .send(TurnUiEvent::Done {
                        text: outcome.text,
                        tools_run: outcome.tools_run,
                        steps: outcome.steps,
                        finished_cleanly: outcome.finished_cleanly,
                        stop_reason,
                        cancelled: outcome.cancelled,
                        prompt_tokens: outcome.usage.prompt_tokens,
                        completion_tokens: outcome.usage.completion_tokens,
                        reasoning_tokens: outcome.usage.reasoning_tokens,
                    })
                    .await;
            }
            Err(TurnWatchdogError::Turn(e)) => {
                let _ = tx.send(TurnUiEvent::Error { message: e }).await;
            }
            Err(TurnWatchdogError::Stopped(s)) => {
                let _ = tx
                    .send(TurnUiEvent::Error {
                        message: s.message(),
                    })
                    .await;
            }
        }
    });
    if stream_flag {
        let stream = futures::stream::unfold(
            (out_rx, model_for_stream),
            |(mut rx, model)| async move {
                let event = rx.recv().await?;
                let frame = match &event {
                    TurnUiEvent::Done {
                        prompt_tokens,
                        completion_tokens,
                        ..
                    } => {
                        let mut v = chunk_json(&model, serde_json::json!({}), Some("stop"));
                        v["usage"] = serde_json::json!({
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens,
                        });
                        format!("data: {v}\n\n")
                    }
                    TurnUiEvent::Error { message } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[error: {message}]")}),
                            Some("stop"),
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::TextDelta(t) => {
                        let c = chunk_json(&model, serde_json::json!({"content": t}), None);
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ThinkingDelta(_) | TurnUiEvent::ReasoningUsage { .. } => {
                        String::new()
                    }
                    TurnUiEvent::ToolResult { .. } => String::new(),
                    TurnUiEvent::SelfRefineFeedback { feedback, .. } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[self-refine feedback: {feedback}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::DelegationUpdated {
                        agent_id, status, ..
                    } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[delegation {agent_id} {status}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::RemoteSteer { from, text } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[steer from {from}: {text}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ToolStarted { tool, .. } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[tool {tool} started]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ToolFinished { tool, is_error } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[tool {tool} finished error={is_error}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ApprovalRequested { tool, .. } => {
                        // OpenAI clients cannot answer approvals: the
                        // ephemeral hub denies after the approval
                        // wait bound (WEB-6) and the watchdog caps
                        // the turn regardless. This frame is
                        // informational.
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[approval requested for {tool}; use the web UI to answer]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                };
                Some((Ok::<_, std::convert::Infallible>(frame), (rx, model)))
            },
        );
        let body_stream =
            futures::stream::once(async move { Ok::<_, std::convert::Infallible>(String::new()) })
                .chain(stream)
                .chain(futures::stream::once(async {
                    Ok::<_, std::convert::Infallible>("data: [DONE]\n\n".to_owned())
                }));
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header("X-Accel-Buffering", "no")
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| Response::new(Body::empty())))
    } else {
        // Non-streaming: drain the channel into one completion.
        let mut full = String::new();
        let mut usage =
            serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0});
        let mut rx = out_rx;
        while let Some(event) = rx.recv().await {
            match event {
                TurnUiEvent::TextDelta(t) => {
                    full.push_str(&t);
                }
                TurnUiEvent::ThinkingDelta(_)
                | TurnUiEvent::ReasoningUsage { .. }
                | TurnUiEvent::ToolResult { .. } => {}
                TurnUiEvent::Done {
                    prompt_tokens,
                    completion_tokens,
                    ..
                } => {
                    usage = serde_json::json!({
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens,
                        "total_tokens": prompt_tokens + completion_tokens,
                    });
                }
                TurnUiEvent::Error { message } => {
                    return Err(err_json(StatusCode::BAD_GATEWAY, &message));
                }
                TurnUiEvent::ToolStarted { tool, .. } => {
                    full.push_str(&format!("[tool {tool} started]\n"));
                }
                TurnUiEvent::ToolFinished { tool, is_error } => {
                    full.push_str(&format!("[tool {tool} finished error={is_error}]\n"));
                }
                TurnUiEvent::ApprovalRequested { tool, .. } => {
                    full.push_str(&format!(
                        "[approval requested for {tool}; use the web UI to answer]\n"
                    ));
                }
                TurnUiEvent::SelfRefineFeedback { feedback, .. } => {
                    full.push_str(&format!("[self-refine feedback: {feedback}]\n"));
                }
                TurnUiEvent::RemoteSteer { from, text } => {
                    full.push_str(&format!("[steer from {from}: {text}]\n"));
                }
                TurnUiEvent::DelegationUpdated {
                    agent_id, status, ..
                } => {
                    full.push_str(&format!("[delegation {agent_id} {status}]\n"));
                }
            }
        }
        let total = usage
            .get("prompt_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            + usage
                .get("completion_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
        usage["total_tokens"] = serde_json::json!(total);
        Ok(Json(serde_json::json!({
            "id": "chatcmpl-primecortex",
            "object": "chat.completion",
            "created": 0,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": full},
                "finish_reason": "stop",
            }],
            "usage": usage,
        }))
        .into_response())
    }
}
