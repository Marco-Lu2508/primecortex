//! W5-T24 WEB findings, part 2: session-mutation locking (WEB-5),
//! settings reset live apply (WEB-12), stateless-turn watchdog and
//! concurrency (WEB-6), team publish auth (WEB-13/14).

use super::*;
use primecortex_core::TurnOutcome;
use std::sync::atomic::{AtomicUsize, Ordering};

fn base_state(token: Option<&str>) -> (Arc<WebState>, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("pc-w5-turns-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "m",
            token.map(ToOwned::to_owned),
            "/tmp",
        )
        .with_data_dir(tmp.clone()),
    );
    (state, tmp)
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

/// WEB-5: rename must serialize with a running turn (the per-session
/// lock), not save a pre-turn snapshot over the turn's results.
#[tokio::test]
async fn rename_blocks_while_turn_lock_held() {
    let (state, _tmp) = base_state(None);
    let session = Session::new_draft("fake", "m", "/tmp");
    let sid = session.id;
    state
        .store
        .save(
            &session,
            &[primecortex_types::Message::user("original prompt")],
        )
        .expect("save");
    let (base, abort) = serve(Arc::clone(&state)).await;

    // Simulate the running turn holding the per-session lock.
    let lock = state.turn_lock(sid).await;
    let guard = lock.lock().await;

    let client = reqwest::Client::new();
    let rename_base = base.clone();
    let rename = tokio::spawn(async move {
        client
            .patch(format!("{rename_base}/api/sessions/{sid}"))
            .json(&serde_json::json!({"title": "renamed while running"}))
            .send()
            .await
    });
    // Give the rename a chance to (incorrectly) complete.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !rename.is_finished(),
        "rename must wait for the turn lock instead of saving over the running turn"
    );
    drop(guard);
    let resp = rename.await.expect("rename task").expect("rename response");
    assert_eq!(resp.status(), 200);
    let (saved, messages) = state.store.load(sid).expect("load after rename");
    assert_eq!(saved.title.as_deref(), Some("renamed while running"));
    assert_eq!(messages.len(), 1, "rename must preserve stored history");
    abort.abort();
}

/// WEB-12: settings reset applies defaults live (approval mode and
/// its backing file), not only to `app-settings.json`.
#[tokio::test]
async fn settings_reset_applies_defaults_live() {
    let (state, tmp) = base_state(None);
    state.approvals.set_mode(ApprovalMode::FullAuto);
    std::fs::write(tmp.join("approval-mode.txt"), "full_auto").expect("write mode");
    state
        .proactive
        .update_config(Some(true), None, None, None)
        .expect("enable proactive");
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/settings/reset"))
        .send()
        .await
        .expect("reset");
    assert_eq!(resp.status(), 200);
    abort.abort();
    assert_eq!(
        state.approvals.mode(),
        ApprovalMode::Ask,
        "reset must restore ask live"
    );
    let mode_file = std::fs::read_to_string(tmp.join("approval-mode.txt")).expect("mode file");
    assert_eq!(mode_file.trim(), "ask", "reset must persist ask mode");
    assert!(
        !state.proactive.snapshot().enabled,
        "reset must disable proactive live"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

fn team_state() -> (Arc<WebState>, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("pc-w5-team-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let ts = Arc::new(primecortex_vault::TeamSyncStore::open(&tmp, None).expect("team store"));
    ts.update_peer_tokens(vec![primecortex_vault::PeerToken {
        token: "peer-tok-a".to_owned(),
        author: "alice".to_owned(),
        node_id: "node-a".to_owned(),
    }])
    .expect("peer tokens");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let state = Arc::new(
        WebState::new(store, runner, "fake", "m", None::<String>, "/tmp")
            .with_data_dir(tmp.clone())
            .with_team_sync(ts),
    );
    (state, tmp)
}

/// WEB-14: the browser UI share flow (session-authenticated, no
/// team bearer header) must be able to publish a local note.
#[tokio::test]
async fn team_local_publish_works_without_peer_bearer() {
    let (state, tmp) = team_state();
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/team/knowledge"))
        .json(&serde_json::json!({"title": "Local Note", "body": "shared from the UI"}))
        .send()
        .await
        .expect("local publish");
    assert_eq!(resp.status(), 200, "local UI publish must work");
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// WEB-13: a bound per-peer token must not publish under a forged
/// author on the single-entry path; its own author is forced.
#[tokio::test]
async fn team_bound_peer_cannot_forge_author_single_entry() {
    let (state, tmp) = team_state();
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let forged = client
        .post(format!("{base}/api/team/knowledge"))
        .bearer_auth("peer-tok-a")
        .json(&serde_json::json!({"title": "Forged", "body": "not alice", "author": "victim"}))
        .send()
        .await
        .expect("forged publish");
    assert_eq!(
        forged.status(),
        403,
        "bound peer forging author must be 403"
    );

    let own = client
        .post(format!("{base}/api/team/knowledge"))
        .bearer_auth("peer-tok-a")
        .json(&serde_json::json!({"title": "Own Note", "body": "really alice"}))
        .send()
        .await
        .expect("own publish");
    assert_eq!(own.status(), 200, "bound peer own publish must pass");
    let body: serde_json::Value = own.json().await.expect("json");
    assert_eq!(
        body["entries"][0]["author"], "alice",
        "author forced to bound identity"
    );
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Runner whose turn never completes (counts entries).
struct HangingRunner {
    entered: Arc<AtomicUsize>,
}

impl TurnRunner for HangingRunner {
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
        self.entered.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { std::future::pending::<Result<TurnOutcome, String>>().await })
    }
}

fn hanging_state(entered: Arc<AtomicUsize>) -> Arc<WebState> {
    Arc::new(WebState::new(
        Arc::new(SessionStore::in_memory().expect("store")),
        Arc::new(HangingRunner { entered }),
        "fake",
        "m",
        None::<String>,
        "/tmp",
    ))
}

/// WEB-6: a hanging stateless (OpenAI-compat) turn is stopped by
/// the watchdog absolute cap instead of leaking forever.
#[tokio::test]
async fn openai_turn_watchdog_stops_hanging_turn() {
    let _env_guard = super::ENV_LOCK.lock().await;
    unsafe { std::env::set_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS", "1") };
    unsafe { std::env::set_var("PRIMECORTEX_WEB_TURN_IDLE_SECS", "0") };
    let entered = Arc::new(AtomicUsize::new(0));
    let (base, abort) = serve(hanging_state(entered)).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .expect("client");
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&serde_json::json!({
            "messages": [{"role": "user", "content": "hang please"}]
        }))
        .send()
        .await
        .expect("watchdog must answer within the client timeout");
    unsafe { std::env::remove_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS") };
    unsafe { std::env::remove_var("PRIMECORTEX_WEB_TURN_IDLE_SECS") };
    assert_eq!(
        resp.status(),
        502,
        "stopped turn surfaces as a bad-gateway error"
    );
    abort.abort();
}

/// WEB-6: stateless turns are concurrency-bounded; the excess
/// request is refused (429) instead of piling up parallel turns.
#[tokio::test]
async fn openai_concurrency_cap_rejects_excess() {
    let _env_guard = super::ENV_LOCK.lock().await;
    unsafe { std::env::set_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS", "30") };
    unsafe { std::env::set_var("PRIMECORTEX_WEB_TURN_IDLE_SECS", "0") };
    let entered = Arc::new(AtomicUsize::new(0));
    let (base, abort) = serve(hanging_state(Arc::clone(&entered))).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        let url = format!("{base}/v1/chat/completions");
        tasks.push(tokio::spawn(async move {
            c.post(url)
                .json(&serde_json::json!({
                    "messages": [{"role": "user", "content": "hang"}]
                }))
                .send()
                .await
        }));
    }
    // Wait until all four permits are held by running turns.
    for _ in 0..60 {
        if entered.load(Ordering::SeqCst) >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        entered.load(Ordering::SeqCst),
        4,
        "four turns should be running"
    );
    let excess = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&serde_json::json!({
            "messages": [{"role": "user", "content": "one too many"}]
        }))
        .send()
        .await
        .expect("excess request must be answered promptly");
    assert_eq!(
        excess.status(),
        429,
        "excess stateless turn must be refused"
    );
    for t in tasks {
        t.abort();
    }
    unsafe { std::env::remove_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS") };
    unsafe { std::env::remove_var("PRIMECORTEX_WEB_TURN_IDLE_SECS") };
    abort.abort();
}

/// A chat whose agent is working opens at once: the saved part from the
/// session, the running part from its stream.
#[tokio::test]
async fn a_working_chat_can_be_opened() {
    let (state, tmp) = base_state(None);
    let session = Session::new_draft("fake", "m", "/tmp");
    let sid = session.id;
    let old = [primecortex_types::Message::user("before")];
    state.store.save(&session, &old).expect("save");
    let live = crate::web::state::LiveTurnStream::new("go on");
    live.from.set(1).expect("from");
    state.live_turns.lock().await.insert(sid, Arc::clone(&live));
    for word in ["one ", "two"] {
        live.push(TurnUiEvent::TextDelta(word.into()));
    }
    // Answered already: must not be asked again.
    live.push(TurnUiEvent::ApprovalRequested {
        approval_id: "gone".into(),
        tool: "bash".into(),
        arguments: serde_json::json!({}),
    });
    let lock = state.turn_lock(sid).await;
    let _working = lock.lock().await;
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();
    let open = client.get(format!("{base}/api/sessions/{sid}")).send();
    let opened: serde_json::Value = tokio::time::timeout(Duration::from_secs(5), open)
        .await
        .expect("must not wait for the turn")
        .expect("open")
        .json()
        .await
        .expect("json");
    assert_eq!(
        opened["live"],
        serde_json::json!({ "from": 1, "text": "go on" })
    );

    let mut stream = client
        .get(format!("{base}/api/sessions/{sid}/stream"))
        .send()
        .await
        .expect("stream");
    let mut seen = String::new();
    while !seen.contains("event: live") {
        let part = stream.chunk().await.expect("chunk").expect("open");
        seen.push_str(&String::from_utf8_lossy(&part));
    }
    assert!(seen.contains(r#"{"text":"one two"}"#), "{seen}");
    assert!(!seen.contains("approval_requested"), "{seen}");
    live.push(TurnUiEvent::TextDelta(" three".into()));
    let part = stream.chunk().await.expect("chunk").expect("open");
    assert!(String::from_utf8_lossy(&part).contains(" three"));
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
