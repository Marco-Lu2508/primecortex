//! W2 item 5: every WebSocket surface accepts a fresh scoped
//! single-use ticket in token mode and refuses a reused, expired,
//! wrong-scope, or missing one; and `consume_ws_ticket` awaits
//! the ticket lock instead of failing a valid ticket under
//! contention (`try_lock`).

use super::*;
use std::time::Instant;

fn token_state() -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    Arc::new(WebState::new(
        store,
        runner,
        "fake",
        "m",
        Some("secret-tok".to_owned()),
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

async fn mint(client: &reqwest::Client, base: &str, scope: &str) -> String {
    let issued: serde_json::Value = client
        .post(format!("{base}/api/ws-ticket"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({ "scope": scope }))
        .send()
        .await
        .expect("mint")
        .json()
        .await
        .expect("json");
    issued["ticket"].as_str().expect("ticket").to_owned()
}

async fn ws_get(client: &reqwest::Client, url: &str) -> reqwest::StatusCode {
    client
        .get(url)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .expect("send")
        .status()
}

#[tokio::test]
async fn ws_routes_accept_fresh_tickets_and_refuse_reused_wrong_scope_missing() {
    let state = token_state();
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();

    for (path, scope) in [
        ("/api/terminal/ws/x", "terminal"),
        ("/api/browser/ws/x", "browser"),
        ("/api/live/ws", "live"),
    ] {
        // Missing ticket: 401.
        assert_eq!(
            ws_get(&client, &format!("{base}{path}")).await,
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} without a ticket"
        );
        // Fresh scoped ticket: the gate passes (handler may still
        // 404/403/101 for an unknown session — never a gate 401).
        let ticket = mint(&client, &base, scope).await;
        let accepted = ws_get(&client, &format!("{base}{path}?ticket={ticket}")).await;
        assert_ne!(
            accepted,
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} with a fresh {scope} ticket must pass the gate"
        );
        // Reused ticket: 401 (single-use).
        assert_eq!(
            ws_get(&client, &format!("{base}{path}?ticket={ticket}")).await,
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} ticket reuse"
        );
        // Wrong scope: a terminal ticket on this surface is 401.
        let wrong_scope = if scope == "terminal" {
            "browser"
        } else {
            "terminal"
        };
        let wrong = mint(&client, &base, wrong_scope).await;
        assert_eq!(
            ws_get(&client, &format!("{base}{path}?ticket={wrong}")).await,
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} with a {wrong_scope} ticket"
        );
    }

    // Expired ticket: 401.
    {
        let mut guard = state.ws_tickets.lock().await;
        guard.insert(
            "expired-ws-ticket".to_owned(),
            crate::web::ratelimit::WsTicket {
                scope: "terminal".to_owned(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
    }
    assert_eq!(
        ws_get(
            &client,
            &format!("{base}/api/terminal/ws/x?ticket=expired-ws-ticket")
        )
        .await,
        reqwest::StatusCode::UNAUTHORIZED,
        "expired ticket"
    );
    abort.abort();
}

#[tokio::test]
async fn ws_ticket_consume_awaits_the_lock_under_contention() {
    let state = token_state();
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();
    let ticket = mint(&client, &base, "terminal").await;

    // Hold the ticket lock: a valid ticket must WAIT, not fail.
    let guard = state.ws_tickets.lock().await;
    let url = format!("{base}/api/terminal/ws/x?ticket={ticket}");
    let client2 = client.clone();
    let pending = tokio::spawn(async move { ws_get(&client2, &url).await });
    // Give the request a chance to (incorrectly) fail fast.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !pending.is_finished(),
        "consume must await the ticket lock, not try_lock-fail"
    );
    drop(guard);
    let status = pending.await.expect("request task");
    assert_ne!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "valid ticket must be accepted once the lock frees"
    );
    abort.abort();
}
