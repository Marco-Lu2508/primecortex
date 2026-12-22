//! H2 regression tests: web turns are bounded by an idle watchdog
//! (events keep resetting it; approval waits do not count) and an
//! absolute cap — never by the old fixed 360 s kill.

use super::*;
use std::pin::Pin;

fn outcome(text: &str) -> TurnOutcome {
    TurnOutcome {
        text: text.to_owned(),
        tools_run: Vec::new(),
        steps: 1,
        finished_cleanly: true,
        usage: Default::default(),
        cancelled: false,
        self_refine_rounds: 0,
        quiet_stop: false,
        loop_guard_stopped: false,
        stall_aborted: false,
        stall_would_nudge: false,
        stall_would_abort: false,
        budget_exhausted: false,
        persist_error: false,
        runaway: primecortex_core::RunawayTelemetry::default(),
        ..Default::default()
    }
}

/// Scripted runner emitting `n` text deltas `gap` apart, then a
/// clean outcome. `events` is the same channel the watchdog
/// observes (the chat handler forwards it to SSE).
struct EmitRunner {
    n: usize,
    gap: Duration,
    text: String,
}

impl TurnRunner for EmitRunner {
    fn run_turn<'a>(
        &'a self,
        _session_id: SessionId,
        _history: &'a mut Vec<Message>,
        _text: String,
        events: mpsc::Sender<TurnUiEvent>,
        _approvals: Arc<ApprovalHub>,
        _cwd: &'a str,
        _persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        let (n, gap, text) = (self.n, self.gap, self.text.clone());
        Box::pin(async move {
            for i in 0..n {
                let _ = events
                    .send(TurnUiEvent::TextDelta(format!("chunk-{i}")))
                    .await;
                tokio::time::sleep(gap).await;
            }
            Ok(outcome(&text))
        })
    }
}

/// Silent runner: never emits, finishes after `dur`.
struct SilentRunner {
    dur: Duration,
}

impl TurnRunner for SilentRunner {
    fn run_turn<'a>(
        &'a self,
        _session_id: SessionId,
        _history: &'a mut Vec<Message>,
        _text: String,
        _events: mpsc::Sender<TurnUiEvent>,
        _approvals: Arc<ApprovalHub>,
        _cwd: &'a str,
        _persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        let dur = self.dur;
        Box::pin(async move {
            tokio::time::sleep(dur).await;
            Ok(outcome("late"))
        })
    }
}

/// Approval-wait runner: emits one approval request, then waits
/// for the hub answer before finishing.
struct ApprovalWaitRunner;

impl TurnRunner for ApprovalWaitRunner {
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        _history: &'a mut Vec<Message>,
        _text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        _cwd: &'a str,
        _persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        Box::pin(async move {
            let (id, rx) = approvals.register(&session_id.to_string(), "shell.run");
            let _ = events
                .send(TurnUiEvent::ApprovalRequested {
                    approval_id: id.clone(),
                    tool: "shell.run".to_owned(),
                    arguments: serde_json::json!({}),
                })
                .await;
            let _ = rx.await;
            Ok(outcome("after-approval"))
        })
    }
}

/// Two-session runner (W2 item 7): `approval_session` waits for an
/// approval answer; every other session is silent for 10 s. Used to
/// prove one session's pending approval does not pause another
/// session's idle watchdog.
struct TwoSessionRunner {
    approval_session: SessionId,
}

impl TurnRunner for TwoSessionRunner {
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        _history: &'a mut Vec<Message>,
        _text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        _cwd: &'a str,
        _persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        let approval_session = self.approval_session;
        Box::pin(async move {
            if session_id == approval_session {
                let (id, rx) = approvals.register(&session_id.to_string(), "shell.run");
                let _ = events
                    .send(TurnUiEvent::ApprovalRequested {
                        approval_id: id.clone(),
                        tool: "shell.run".to_owned(),
                        arguments: serde_json::json!({}),
                    })
                    .await;
                let _ = rx.await;
                Ok(outcome("after-approval"))
            } else {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(outcome("late"))
            }
        })
    }
}

fn state_with(runner: Arc<dyn TurnRunner>) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    Arc::new(WebState::new(
        store,
        runner,
        "fake",
        "m",
        None::<String>,
        "/tmp",
    ))
}

async fn serve(state: Arc<WebState>) -> (String, tokio::task::AbortHandle) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), srv.abort_handle())
}

async fn chat_and_collect(client: &reqwest::Client, base: &str, session_id: SessionId) -> String {
    let resp = client
        .post(format!("{base}/api/sessions/{session_id}/chat"))
        .json(&serde_json::json!({"text": "go"}))
        .send()
        .await
        .expect("chat");
    assert_eq!(resp.status(), 200);
    resp.text().await.expect("sse body")
}

fn session(state: &Arc<WebState>) -> SessionId {
    let s = Session::new_draft("fake", "m", "/tmp");
    state.store.save(&s, &[]).expect("save");
    s.id
}

fn set_watchdog_envs() {
    unsafe {
        std::env::set_var("PRIMECORTEX_WEB_TURN_IDLE_SECS", "1");
        std::env::set_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS", "30");
    }
}

fn clear_watchdog_envs() {
    unsafe {
        std::env::remove_var("PRIMECORTEX_WEB_TURN_IDLE_SECS");
        std::env::remove_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS");
    }
}

/// Serialized scenarios (env vars are process-global): emitting,
/// silent, and approval-wait turns under a 1 s idle window / 30 s cap.
#[tokio::test]
async fn turn_watchdog_scenarios() {
    let _env_guard = super::ENV_LOCK.lock().await;
    let client = reqwest::Client::new();

    // 1. Emitting every 100 ms for ~1.2 s: watchdog must not fire.
    {
        let state = state_with(Arc::new(EmitRunner {
            n: 12,
            gap: Duration::from_millis(100),
            text: "done-emitting".to_owned(),
        }));
        let id = session(&state);
        let (base, abort) = serve(state).await;
        set_watchdog_envs();
        let body = chat_and_collect(&client, &base, id).await;
        clear_watchdog_envs();
        assert!(
            body.contains("done-emitting"),
            "clean finish expected:\n{body}"
        );
        assert!(!body.contains("idle"), "watchdog must not fire:\n{body}");
        abort.abort();
    }

    // 2. Silent for 10 s: idle watchdog stops it early.
    {
        let state = state_with(Arc::new(SilentRunner {
            dur: Duration::from_secs(10),
        }));
        let id = session(&state);
        let (base, abort) = serve(state).await;
        set_watchdog_envs();
        let started = std::time::Instant::now();
        let body = chat_and_collect(&client, &base, id).await;
        clear_watchdog_envs();
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "watchdog must fire early"
        );
        assert!(
            body.contains("idle") || body.contains("stopped"),
            "idle stop expected:\n{body}"
        );
        abort.abort();
    }

    // 3. Approval wait of 1.5 s > idle window: must not trip.
    {
        use futures::StreamExt;
        let state = state_with(Arc::new(ApprovalWaitRunner));
        let id = session(&state);
        let (base, abort) = serve(state).await;
        set_watchdog_envs();
        let resp = client
            .post(format!("{base}/api/sessions/{id}/chat"))
            .json(&serde_json::json!({"text": "go"}))
            .send()
            .await
            .expect("chat");
        assert_eq!(resp.status(), 200);
        let mut stream = resp.bytes_stream();
        let mut body = String::new();
        // Answer after ~1.5 s: collect a delay before answering.
        let answer_due = std::time::Instant::now() + Duration::from_millis(1500);
        let mut answered = false;
        loop {
            match tokio::time::timeout(Duration::from_millis(100), stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    body.push_str(&String::from_utf8_lossy(&chunk));
                }
                Ok(Some(Err(_))) | Ok(None) => break,
                Err(_) => {}
            }
            if !answered
                && std::time::Instant::now() >= answer_due
                && let Some(pos) = body.find("\"approval_id\":\"")
            {
                // SAFETY-UTF8: `pos + marker.len()` crosses the ASCII
                // marker matched by `find` on the same string.
                #[allow(clippy::string_slice)]
                let rest = &body[pos + "\"approval_id\":\"".len()..];
                let aid = rest.split('"').next().unwrap_or_default().to_owned();
                if !aid.is_empty() {
                    // Approve via a fresh request; ignore result shape.
                    let _ = client
                        .post(format!("{base}/api/sessions/{id}/approve"))
                        .json(&serde_json::json!({"approval_id": aid, "approved": true}))
                        .send()
                        .await;
                    answered = true;
                }
            }
            if body.contains("event: done") || body.contains("event: error") {
                break;
            }
        }
        clear_watchdog_envs();
        assert!(answered, "approval must have been answered");
        assert!(
            body.contains("after-approval"),
            "turn must finish after approval wait:\n{body}"
        );
        assert!(
            !body.contains("idle"),
            "approval wait must not trip the idle watchdog:\n{body}"
        );
        abort.abort();
    }

    // 4. Two sessions (W2 item 7): session B's pending approval
    // must NOT pause session A's idle watchdog — A (silent 10 s)
    // still stops at the 1 s idle window while B waits.
    {
        use futures::StreamExt;
        use std::sync::{Arc as StdArc, Mutex};
        // Pre-create both session drafts so the runner knows which
        // id waits for approval; then persist them in the state.
        let draft_b = Session::new_draft("fake", "m", "/tmp");
        let draft_a = Session::new_draft("fake", "m", "/tmp");
        let approval_id_session = draft_b.id;
        let silent_session = draft_a.id;
        let state = state_with(Arc::new(TwoSessionRunner {
            approval_session: approval_id_session,
        }));
        state.store.save(&draft_b, &[]).expect("save B");
        state.store.save(&draft_a, &[]).expect("save A");
        let (base, abort) = serve(Arc::clone(&state)).await;
        set_watchdog_envs();
        // Start B's approval-waiting turn in the background.
        let b_body = StdArc::new(Mutex::new(String::new()));
        let b_collected = StdArc::clone(&b_body);
        let b_client = client.clone();
        let b_base = base.clone();
        let b_task = tokio::spawn(async move {
            let resp = b_client
                .post(format!("{b_base}/api/sessions/{approval_id_session}/chat"))
                .json(&serde_json::json!({"text": "go"}))
                .send()
                .await
                .expect("chat B");
            assert_eq!(resp.status(), 200);
            let mut stream = resp.bytes_stream();
            while let Some(Ok(chunk)) = stream.next().await {
                b_collected
                    .lock()
                    .expect("mutex")
                    .push_str(&String::from_utf8_lossy(&chunk));
            }
        });
        // Wait until B's approval is pending (its SSE approval frame).
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let seen = b_body.lock().expect("mutex").contains("\"approval_id\":\"");
            if seen || std::time::Instant::now() >= deadline {
                assert!(seen, "B approval must become pending");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // A's silent turn must idle-stop at ~1 s despite B's wait.
        let started = std::time::Instant::now();
        let body_a = chat_and_collect(&client, &base, silent_session).await;
        clear_watchdog_envs();
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "A must idle-stop early"
        );
        assert!(
            body_a.contains("idle") || body_a.contains("stopped"),
            "A idle stop expected:\n{body_a}"
        );
        // Answer B; its turn finishes cleanly.
        let aid = {
            let text = b_body.lock().expect("mutex").clone();
            let pos = text.find("\"approval_id\":\"").expect("approval id");
            // SAFETY-UTF8: as above (marker matched by `find`).
            #[allow(clippy::string_slice)]
            let rest = &text[pos + "\"approval_id\":\"".len()..];
            rest.split('"').next().unwrap_or_default().to_owned()
        };
        let _ = client
            .post(format!("{base}/api/sessions/{approval_id_session}/approve"))
            .json(&serde_json::json!({"approval_id": aid, "approved": true}))
            .send()
            .await;
        let _ = tokio::time::timeout(Duration::from_secs(3), b_task).await;
        let text_b = b_body.lock().expect("mutex").clone();
        assert!(
            text_b.contains("after-approval"),
            "B must finish after its own approval:\n{text_b}"
        );
        abort.abort();
    }
}

/// The replay of a finished turn is kept for a while; the next message
/// used to wait until it was gone.
#[tokio::test]
async fn the_next_message_starts_at_once() {
    let state = state_with(Arc::new(SilentRunner {
        dur: Duration::from_millis(10),
    }));
    let id = session(&state);
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let started = std::time::Instant::now();
    for _ in 0..3 {
        let body = chat_and_collect(&client, &base, id).await;
        assert!(body.contains("event: done"), "{body}");
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "three turns took {took:?}");
    abort.abort();
}
