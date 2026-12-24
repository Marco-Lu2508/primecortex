//! Chat turn handlers: SSE streaming turn, approval answers,
//! live re-attach stream, and the favicon.

use super::*;

// ---------------------------------------------------------------------------
// Chat (SSE) + approval answer
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct ChatBody {
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) attachments: Vec<WebAttachmentInput>,
    // NOTE: no `approval_mode` field — the approval mode is a
    // privileged setting changed only via POST /api/approval-mode
    // (step-up-gated for full_auto) or POST /api/settings. Unknown
    // JSON fields are ignored by serde, so old clients keep working.
}

#[derive(Deserialize)]
pub(crate) struct ApproveBody {
    pub(crate) approval_id: String,
    pub(crate) approved: bool,
    /// T17A: when true and `approved`, also save an exact-args
    /// rule for this identical call ("always allow this exact
    /// call"). Additive; old clients omit it (default false).
    #[serde(default)]
    pub(crate) remember: bool,
    /// Row B4: four-way browser-permission answer
    /// (`once`/`site`/`all`/`decline`) for ids from
    /// `browser.permission-*`. When present it answers the
    /// permission channel instead of the bool approval channel.
    #[serde(default)]
    pub(crate) browser_answer: Option<String>,
}

pub(crate) async fn approve(
    State(state): State<Arc<WebState>>,
    AxPath(_id): AxPath<String>,
    Json(body): Json<ApproveBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if let Some(choice) = &body.browser_answer {
        if state.approvals.answer_perm(&body.approval_id, choice) {
            return Ok(Json(serde_json::json!({ "answered": true })));
        }
        return Err(err_json(
            StatusCode::NOT_FOUND,
            "unknown or already-answered browser permission",
        ));
    }
    let answered =
        state
            .approvals
            .answer_remembered(&body.approval_id, body.approved, body.remember);
    if answered {
        Ok(Json(serde_json::json!({"answered": true})))
    } else {
        Err(err_json(
            StatusCode::NOT_FOUND,
            "unknown or already-answered approval_id",
        ))
    }
}

pub(crate) async fn chat(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
    Json(body): Json<ChatBody>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    // Existence probe only (404 semantics unchanged); the history
    // actually used by the turn is loaded inside the turn lock in
    // the spawned task below (WEB-5), so two rapid chats cannot
    // both branch from the same stale snapshot.
    let _ = state.store.load(id).map_err(|e| store_err(&e))?;
    let attachments = body.attachments;
    let text = if body.text.trim().is_empty() {
        if attachments.is_empty() {
            return Err(err_json(StatusCode::BAD_REQUEST, "text must not be empty"));
        }
        "Please analyze the attached file(s).".to_owned()
    } else {
        body.text
    };
    let lock = state.turn_lock(id).await;
    // SSE stream: run the turn in a spawned task feeding a channel;
    // the response streams frames as they arrive.
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(64);
    let runner = state.runner.clone();
    let approvals = state.approvals.clone();
    let cwd = state.cwd.clone();

    // Mentions (Codeg-parity): `@agent:`/`@assistant:` are
    // non-blocking handoffs — the task card appears in the timeline
    // immediately and its result streams back as
    // `delegation_updated` frames on this same SSE stream (the
    // watcher task below polls the hub). `@file:`/`@session:` stay
    // plain references in the lead's prompt text.
    let mentions = parse_mentions(&text);
    let mut delegation_ids: Vec<String> = Vec::new();
    for mention in &mentions {
        let (agent_ref, assistant) = match mention {
            Mention::Agent(id) => (id.clone(), None),
            Mention::Assistant(name) => match state.assistants.get(name) {
                Some(a) => (a.agent_id.clone(), Some(a)),
                None => (name.clone(), None),
            },
            Mention::File(_) | Mention::Session(_) | Mention::Computer | Mention::App(_) => {
                continue;
            }
        };
        let task_text = text.clone();
        match delegation_context(&state, assistant).await {
            Ok(ctx) => {
                match primecortex_orchestrate::handoff(
                    &ctx,
                    &id.to_string(),
                    &agent_ref,
                    &task_text,
                    state.delegation_depth,
                )
                .await
                {
                    Ok(created) => {
                        let _ = tx
                            .send(TurnUiEvent::DelegationUpdated {
                                id: created.id.clone(),
                                agent_id: created.agent_id.clone(),
                                status: created.status.label().to_owned(),
                                result: None,
                                error: None,
                            })
                            .await;
                        delegation_ids.push(created.id);
                    }
                    Err(e) => {
                        let _ = tx
                            .send(TurnUiEvent::DelegationUpdated {
                                id: String::new(),
                                agent_id: agent_ref,
                                status: "failed".to_owned(),
                                result: None,
                                error: Some(e.to_string()),
                            })
                            .await;
                    }
                }
            }
            Err(e) => {
                let _ = tx
                    .send(TurnUiEvent::Error {
                        message: e.to_string(),
                    })
                    .await;
            }
        }
    }
    // Watch delegated tasks: forward every status change as a card
    // update until they finish (bounded poll, hub is in-memory).
    if !delegation_ids.is_empty() {
        let watch_tx = tx.clone();
        let hub = state.delegations.clone();
        tokio::spawn(async move {
            let mut seen: HashMap<String, String> = HashMap::new();
            let watch_deadline = tokio::time::Instant::now() + Duration::from_secs(600);
            loop {
                let mut all_done = true;
                for did in &delegation_ids {
                    if let Some(d) = hub.get(did).await {
                        let label = d.status.label().to_owned();
                        if seen.get(did) != Some(&label) {
                            seen.insert(did.clone(), label.clone());
                            let _ = watch_tx
                                .send(TurnUiEvent::DelegationUpdated {
                                    id: d.id.clone(),
                                    agent_id: d.agent_id.clone(),
                                    status: label,
                                    result: d.result.clone(),
                                    error: d.error.clone(),
                                })
                                .await;
                        }
                        if d.status == primecortex_orchestrate::DelegationStatus::Running {
                            all_done = false;
                        }
                    }
                }
                if all_done || tokio::time::Instant::now() > watch_deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }

    let running = state.running_turns.clone();
    let live_turns = state.live_turns.clone();
    let inbox = state.inbox.clone();
    let live = LiveTurnStream::new(&text);
    let live_rx = live.tx.subscribe();
    {
        live_turns.lock().await.insert(id, Arc::clone(&live));
    }

    // Pump mpsc events into the detached replay+broadcast handle so closing the browser
    // window NEVER stalls or drops events from the running agent turn!
    // The same pump feeds the idle-watchdog tap channel.
    let live_pump = Arc::clone(&live);
    let (tap_tx, tap_rx) = mpsc::channel::<TurnUiEvent>(64);
    tokio::spawn(async move {
        let mut rx = rx;
        while let Some(event) = rx.recv().await {
            let _ = tap_tx.try_send(event.clone());
            live_pump.push(event);
        }
        live_pump.finish();
    });

    let live_done = Arc::clone(&live);
    let live_turns_cleanup = Arc::clone(&live_turns);
    let turn_store = state.store.clone();
    let turn_remote = state.remote.clone();
    tokio::spawn(async move {
        let guard = lock.lock().await;
        running.lock().await.insert(id);
        let started = tokio::time::Instant::now();
        // WEB-5: load history (and drain queued steers) INSIDE the
        // turn lock, so this turn branches from the latest saved
        // state — never from a snapshot taken before a prior turn
        // or a rename/compact/delete raced us.
        let mut history = match turn_store.load(id) {
            Ok((_, loaded)) => loaded,
            Err(e) => {
                let _ = tx
                    .send(TurnUiEvent::Error {
                        message: e.to_string(),
                    })
                    .await;
                running.lock().await.remove(&id);
                drop(tx);
                drop(guard);
                tokio::time::sleep(Duration::from_secs(15)).await;
                let mut map = live_turns_cleanup.lock().await;
                if map.get(&id).is_some_and(|h| Arc::ptr_eq(h, &live_done)) {
                    map.remove(&id);
                }
                return;
            }
        };
        let _ = live_done.from.set(history.len());
        // Steer messages queued by paired devices (or this tab) while no
        // turn ran land here as a system note ahead of the new prompt —
        // honest, visible in the transcript, never silently dropped.
        for steer in &turn_remote.drain_steer(id).await {
            history.push(Message::system(format!(
                "[steer from {}] {}",
                steer.from, steer.text
            )));
        }
        // Idle watchdog + absolute cap (env-tunable, defaults
        // 600 s idle / 3600 s absolute): the agent's own step/token
        // budget stays the primary bound. Long coding turns and
        // turns waiting on a human approval are never hard-killed
        // by a fixed clock.
        let turn_fut = runner.run_turn_with_attachments(
            id,
            &mut history,
            text,
            attachments,
            tx.clone(),
            approvals.clone(),
            &cwd,
            true,
        );
        let result = match run_turn_watched(turn_fut, tap_rx, &approvals, id).await {
            Ok(outcome) => Ok(outcome),
            Err(TurnWatchdogError::Turn(e)) => Err(e),
            Err(TurnWatchdogError::Stopped(s)) => Err(s.message()),
        };
        running.lock().await.remove(&id);
        match result {
            Ok(outcome) => {
                let stop_reason = outcome.stop_reason().to_owned();
                let summary = primecortex_types::truncate_preview(&outcome.text, 240);
                let detached = live_done.receiver_count() == 0;
                let long_run = started.elapsed() >= Duration::from_secs(20);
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
                // Proactive "Dot"-style completion notification when a turn finishes while
                // the user closed the window or after a long autonomous run!
                if (detached || long_run) && !outcome.cancelled && !summary.trim().is_empty() {
                    let _ = inbox.push(
                        "Hintergrund-Aufgabe fertig",
                        summary,
                        "info",
                        "agent",
                        None,
                        Some(id.to_string()),
                    );
                }
            }
            Err(e) => {
                let _ = tx.send(TurnUiEvent::Error { message: e.clone() }).await;
                if live_done.receiver_count() == 0 {
                    let _ = inbox.push(
                        "Hintergrund-Aufgabe fehlgeschlagen",
                        e,
                        "warn",
                        "agent",
                        None,
                        Some(id.to_string()),
                    );
                }
            }
        }
        drop(tx);
        // The next message must not wait for the cleanup below.
        drop(guard);
        // Keep replay handle briefly for late re-attaches, then prune.
        tokio::time::sleep(Duration::from_secs(15)).await;
        let mut map = live_turns_cleanup.lock().await;
        if map.get(&id).is_some_and(|h| Arc::ptr_eq(h, &live_done)) {
            map.remove(&id);
        }
    });

    let stream = futures::stream::unfold(
        (live_rx, live, false),
        |(mut brx, handle, done)| async move {
            if done {
                return None;
            }
            loop {
                match tokio::time::timeout(Duration::from_secs(15), brx.recv()).await {
                    Ok(Ok(frame)) => {
                        let is_terminal = frame.starts_with("event: done\n")
                            || frame.starts_with("event: error\n");
                        return Some((
                            Ok::<_, std::convert::Infallible>(frame),
                            (brx, handle, is_terminal),
                        ));
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
                    Err(_) => {
                        // Periodic SSE comment keepalive prevents browser/proxy idle stream drops
                        // during long thinking or multi-step browser automation turns.
                        return Some((
                            Ok::<_, std::convert::Infallible>(": keepalive\n\n".to_owned()),
                            (brx, handle, false),
                        ));
                    }
                }
            }
        },
    );
    let body = Body::from_stream(stream);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Live-reattach SSE endpoint (`GET /api/sessions/{id}/stream`) for detached background turns.
pub(crate) async fn attach_session_stream(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let handle = state.live_turns.lock().await.get(&id).cloned();
    let Some(handle) = handle else {
        return Err(err_json(StatusCode::NOT_FOUND, "no active background turn"));
    };
    let (events, rx) = handle.join();
    let replay_done = matches!(
        events.last(),
        Some(TurnUiEvent::Done { .. } | TurnUiEvent::Error { .. })
    ) || handle.is_finished();
    let mut replay: Vec<String> = events
        .iter()
        .filter(|event| match event {
            // Answered in the meantime.
            TurnUiEvent::ApprovalRequested { approval_id, .. } => {
                state.approvals.is_open(approval_id)
            }
            _ => true,
        })
        .map(sse_frame)
        .collect();
    // What follows happens now. The end itself is the last frame.
    let at = replay.len() - usize::from(replay_done && !replay.is_empty());
    replay.insert(at, "event: live\ndata: {}\n\n".to_owned());
    let replay_stream =
        futures::stream::iter(replay.into_iter().map(Ok::<_, std::convert::Infallible>));
    let tail_stream =
        futures::stream::unfold((rx, handle, replay_done), |(mut brx, h, done)| async move {
            if done {
                return None;
            }
            loop {
                match brx.recv().await {
                    Ok(frame) => {
                        let stop = frame.starts_with("event: done\n")
                            || frame.starts_with("event: error\n");
                        return Some((Ok::<_, std::convert::Infallible>(frame), (brx, h, stop)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
    let combined = futures::StreamExt::chain(replay_stream, tail_stream);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(combined))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Serve crisp PrimeCortex SVG favicon (`/favicon.svg` and `/favicon.ico`).
pub(crate) async fn favicon_handler() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(FAVICON_SVG))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
