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
        _session_id: SessionId,
        _history: &'a mut Vec<Message>,
        _text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        _cwd: &'a str,
        _persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        Box::pin(async move {
            let (id, rx) = approvals.register("shell.run");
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
}
