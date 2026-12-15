//! Remote-control handlers: device pairing, live transcript
//! stream, and steer messages.

use super::*;

// ---------------------------------------------------------------------------
// Remote control (local variant): pairing, device list, live SSE
// transcript subscription, steer messages (wave 6.6)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct PairStartBody {
    #[serde(default)]
    pub(crate) label: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct PairCompleteBody {
    pub(crate) code: String,
    #[serde(default)]
    pub(crate) label: Option<String>,
}

/// `POST /api/remote/pair/start` — the primary browser asks for a
/// one-time pairing code to show (and the second device will enter
/// it). Single pending code at a time; starting again replaces it.
/// Codes are 10 CSPRNG chars, expire after 5 minutes, and are
/// invalidated after 5 wrong completion attempts.
pub(crate) async fn pair_start(
    State(state): State<Arc<WebState>>,
    Json(body): Json<PairStartBody>,
) -> Json<serde_json::Value> {
    let _ = &body.label;
    let code = RemoteHub::new_pairing_code();
    *state.pending_pairing_code.lock().await = Some(PendingPairingCode {
        code: code.clone(),
        expires_at: std::time::Instant::now() + std::time::Duration::from_secs(300),
        attempts: 0,
    });
    Json(serde_json::json!({
        "pairing_code": code,
        "label": body.label,
        "hint": "enter this code on the second device (POST /api/remote/pair/complete); valid 5 minutes",
    }))
}

/// `POST /api/remote/pair/complete` — second device exchanges the
/// one-time code for a long-lived device credential (shown once).
/// Wrong codes count toward invalidation (5 strikes) and the
/// per-IP pairing limiter; expired/invalidated codes return 410.
pub(crate) async fn pair_complete(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    Json(body): Json<PairCompleteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let peer_key = peer
        .0
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    if state.pair_limiter.is_locked(&peer_key).await {
        return Err(err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed pairing attempts — retry later",
        ));
    }
    let mut pending = state.pending_pairing_code.lock().await;
    let Some(p) = pending.as_mut() else {
        return Err(err_json(
            StatusCode::GONE,
            "no pairing in progress (start one in the primary browser first)",
        ));
    };
    if p.expires_at <= std::time::Instant::now() {
        *pending = None;
        return Err(err_json(StatusCode::GONE, "pairing code expired"));
    }
    if !constant_time_eq(body.code.trim().as_bytes(), p.code.as_bytes()) {
        p.attempts = p.attempts.saturating_add(1);
        let exhausted = p.attempts >= 5;
        if exhausted {
            *pending = None;
        }
        drop(pending);
        state.pair_limiter.record_failure(&peer_key).await;
        return Err(if exhausted {
            err_json(
                StatusCode::GONE,
                "pairing code invalidated after too many wrong attempts",
            )
        } else {
            err_json(StatusCode::UNAUTHORIZED, "invalid pairing code")
        });
    }
    *pending = None;
    drop(pending);
    state.pair_limiter.record_success(&peer_key).await;
    let device = state
        .remote
        .pair(&body.code, body.label.clone())
        .await
        .ok_or_else(|| err_json(StatusCode::INTERNAL_SERVER_ERROR, "pairing failed"))?;
    Ok(Json(serde_json::json!({
        "device_id": device.id,
        "label": device.label,
        "credential": device.credential,
        "paired_at": device.paired_at,
        "note": "store this credential on the device; it is shown only here and can be revoked in the device list",
    })))
}

/// `GET /api/remote/devices` — paired devices (credentials hidden).
pub(crate) async fn list_devices(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "devices": state.remote.list().await,
    }))
}

/// `DELETE /api/remote/devices/{id}` — revoke a paired device.
pub(crate) async fn revoke_device(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if state.remote.revoke(&id).await {
        Ok(Json(serde_json::json!({"revoked": id})))
    } else {
        Err(err_json(StatusCode::NOT_FOUND, "unknown device id"))
    }
}

/// Device credential from `X-PrimeCortex-Device` (or Bearer fallback
/// when the global token is unset — the gate already ran).
pub(crate) fn device_credential(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-primecortex-device")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_owned())
}

/// `GET /api/sessions/{id}/remote-stream` — live transcript SSE for
/// a second device/tab: replays the stored history first, then
/// streams live turn events (text, tools, approvals, steers,
/// delegations) as they happen. Token-gated like the rest of /api;
/// a paired-device credential is accepted additionally.
pub(crate) async fn remote_stream(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id_text): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let (session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    // Authorization: *** token gate already passed (when set).
    // A device credential, when presented, must be live (WEB-1:
    // no token-present bypass for a revoked device header).
    if let Some(cred) = device_credential(&headers)
        && state.remote.device_for_credential(&cred).await.is_none()
    {
        return Err(err_json(
            StatusCode::UNAUTHORIZED,
            "invalid or revoked device credential",
        ));
    }
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(128);
    state.remote.subscribe(id, tx.clone()).await;
    // Replay stored history as text_delta/tool frames first.
    for m in &messages {
        for part in &m.content {
            let ev = match part {
                ContentPart::Text { text } => Some(TurnUiEvent::TextDelta(text.clone())),
                ContentPart::ToolCall {
                    name, arguments, ..
                } => Some(TurnUiEvent::ToolStarted {
                    tool: name.clone(),
                    arguments: arguments.clone(),
                }),
                ContentPart::ToolResult { name, is_error, .. } => Some(TurnUiEvent::ToolFinished {
                    tool: name.clone(),
                    is_error: *is_error,
                }),
                ContentPart::Thinking { text } => {
                    Some(TurnUiEvent::TextDelta(format!("(thinking) {text}")))
                }
                ContentPart::Media {
                    mime_type,
                    filename,
                    ..
                } => Some(TurnUiEvent::TextDelta(format!(
                    "[attachment: {} ({mime_type})]",
                    filename.as_deref().unwrap_or("file")
                ))),
                ContentPart::ThoughtSignature { .. } => None,
            };
            if let Some(ev) = ev {
                let _ = tx.try_send(ev);
            }
        }
    }
    let _ = &session;
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        let event = rx.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(sse_frame(&event)), rx))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

#[derive(Deserialize)]
pub(crate) struct SteerBody {
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) from: Option<String>,
}

/// `POST /api/sessions/{id}/steer` — a paired device (or the primary
/// tab) steers the running session: queued for the next step
/// boundary and broadcast live to all transcript subscribers.
pub(crate) async fn steer_session(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id_text): AxPath<String>,
    Json(body): Json<SteerBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    // Session must exist (honest 404, no phantom steer inbox growth
    // beyond a bounded map entry for real sessions).
    let _ = state.store.load(id).map_err(|e| store_err(&e))?;
    if body.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "steer text must not be empty",
        ));
    }
    let from = body
        .from
        .clone()
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| {
            if device_credential(&headers).is_some() {
                "paired device".to_owned()
            } else {
                "browser".to_owned()
            }
        });
    // WEB-1: a presented device credential must be live AND
    // allowed to steer (`can_steer`); a stale/revoked header never
    // rides along on another credential.
    if let Some(cred) = device_credential(&headers) {
        match state.remote.device_for_credential(&cred).await {
            Some(device) if device.can_steer => {}
            Some(_) => {
                return Err(err_json(
                    StatusCode::FORBIDDEN,
                    "paired device is not allowed to steer sessions",
                ));
            }
            None => {
                return Err(err_json(
                    StatusCode::UNAUTHORIZED,
                    "invalid or revoked device credential",
                ));
            }
        }
    }
    let injected_live = state.remote.push_live_steer(id, &body.text).await;
    if !injected_live {
        let msg = SteerMessage {
            from: from.clone(),
            text: body.text.clone(),
            at: chrono::Utc::now().timestamp(),
        };
        state.remote.queue_steer(id, msg).await;
    }
    state
        .remote
        .broadcast(
            id,
            TurnUiEvent::RemoteSteer {
                from,
                text: body.text,
            },
        )
        .await;
    Ok(Json(serde_json::json!({
        "queued": true,
        "live": injected_live,
        "session_id": id.to_string(),
    })))
}
