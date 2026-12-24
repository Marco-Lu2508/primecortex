use super::*;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn chat(id: &str) -> ToolContext {
    ToolContext {
        cwd: ".".into(),
        session_id: id.into(),
    }
}

#[tokio::test]
async fn a_second_chat_does_not_get_the_browser_of_the_first() {
    let _guard = fake_shared_lock().lock().await;
    close_browser_session("shared").await;
    let ws_url = super::super::close_tests::spawn_fake_cdp().await;
    plant_fake_shared_session(&ws_url).await.expect("plant");
    let (a, b) = (chat("two-a"), chat("two-b"));
    let none = serde_json::json!({});
    // Nobody works there yet: the first one to use it gets it.
    assert_eq!(resolve_browser_session(&a, &none).expect("a"), "shared");
    assert!(resolve_browser_session(&b, &none).is_err());
    assert_eq!(resolve_browser_session_or_shared(&b, &none), "two-b");
    assert_eq!(resolve_browser_session(&a, &none).expect("a"), "shared");
    // Closed: free for everyone.
    close_browser_session("shared").await;
    assert_eq!(resolve_browser_session_or_shared(&b, &none), "shared");
}

/// Connection whose messages the test writes and reads itself.
fn wire() -> (
    Arc<CdpConn>,
    mpsc::UnboundedSender<String>,
    mpsc::UnboundedReceiver<String>,
) {
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
    let messages = futures::stream::unfold(in_rx, |mut rx| async move {
        let text = rx.recv().await?;
        Some((text, rx))
    });
    let conn = CdpConn::spawn_stream(
        out_tx,
        tokio::spawn(async {}),
        messages,
        watch::channel(None).0,
        watch::channel(BrowserPageMeta::default()).0,
        Arc::default(),
        allow_private_fetch_flag(false),
        Arc::new(PrivateOriginAllowlist::default()),
        super::super::fetch_policy::FetchPolicy::default(),
    );
    (conn, in_tx, out_rx)
}

fn fork_of(conn: &Arc<CdpConn>) -> Arc<CdpConn> {
    CdpConn::fork(
        conn,
        watch::channel(None).0,
        watch::channel(BrowserPageMeta::default()).0,
        Arc::default(),
        allow_private_fetch_flag(false),
        Arc::new(PrivateOriginAllowlist::default()),
        super::super::fetch_policy::FetchPolicy::default(),
    )
}

#[tokio::test]
async fn tabs_on_one_pipe_get_only_their_own_answers() {
    let (base, server, mut sent) = wire();
    base.set_session_id(Some("S1".into()));
    let fork = fork_of(&base);
    fork.set_session_id(Some("S2".into()));
    let answer = tokio::spawn(async move {
        // Both use the same numbers; answered in the other order.
        let mut asked = Vec::new();
        for _ in 0..3 {
            let v: serde_json::Value =
                serde_json::from_str(&sent.recv().await.expect("request")).expect("json");
            asked.push(v);
        }
        for v in asked.iter().rev() {
            let mut reply = serde_json::json!({ "id": v["id"], "result": { "of": v["method"] } });
            if v["sessionId"].is_string() {
                reply["sessionId"] = v["sessionId"].clone();
            }
            server.send(reply.to_string()).expect("send");
        }
        server
    });
    let none = || serde_json::json!({});
    let (one, two, browser) = tokio::join!(
        base.call("One", none()),
        fork.call("Two", none()),
        fork.call_browser("Browser", none()),
    );
    assert_eq!(one.expect("one")["of"], "One");
    assert_eq!(two.expect("two")["of"], "Two");
    assert_eq!(browser.expect("browser")["of"], "Browser");
    // The tab is closed: only its connection ends.
    let server = answer.await.expect("server");
    let gone = serde_json::json!({
        "method": "Target.detachedFromTarget", "params": { "sessionId": "S2" }
    });
    server.send(gone.to_string()).expect("send");
    let ended = async {
        while !fork.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), ended).await;
    assert!(fork.is_closed(), "the tab is gone");
    assert!(!base.is_closed());
}

const PAGE: &str = r#"<!doctype html><title>Page</title><input id=t autofocus>
<script>let n=0;(function f(){n++;requestAnimationFrame(f)})();
document.cookie="seen=1";</script>"#;

async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

/// Type `letter` 25 times like an agent does, and return what the page has.
async fn work(ctx: ToolContext, letter: &str) -> (String, String, u64, u64) {
    let key = resolve_browser_session(&ctx, &serde_json::json!({})).expect("session");
    let arc = get_owned_session(&ctx, &key).await.expect("owned");
    let mut s = arc.lock().await;
    let frames = |v: Option<String>| v.and_then(|v| v.parse().ok()).unwrap_or(0);
    let before = frames(eval_string(&mut s, "String(n)").await);
    eval_string(&mut s, "document.getElementById('t').focus(),'ok'").await;
    for _ in 0..25 {
        s.cdp("Input.insertText", serde_json::json!({ "text": letter }))
            .await
            .expect("type");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let shot = tokio::time::timeout(
        Duration::from_secs(5),
        s.cdp("Page.captureScreenshot", serde_json::json!({})),
    );
    assert!(shot.await.expect("in time").expect("shot")["data"].is_string());
    let url = eval_string(&mut s, "location.pathname + ' ' + document.cookie").await;
    let text = eval_string(&mut s, "document.getElementById('t').value").await;
    let after = frames(eval_string(&mut s, "String(n)").await);
    (
        url.unwrap_or_default(),
        text.unwrap_or_default(),
        before,
        after,
    )
}

#[tokio::test]
#[ignore = "needs a real Chromium binary via PRIMECORTEX_CHROMIUM env var"]
async fn two_chats_work_in_the_users_browser_at_the_same_time() {
    if std::env::var("PRIMECORTEX_CHROMIUM").map_or(true, |v| v.trim().is_empty()) {
        return;
    }
    let _guard = fake_shared_lock().lock().await;
    close_browser_session("shared").await;
    let profile = std::env::temp_dir().join(format!("pc-two-{}", uuid::Uuid::new_v4()));
    let base = site().await;
    let allow = Arc::new(PrivateOriginAllowlist::from_origin(&base).expect("origin"));
    let (a, b, c) = (chat("par-a"), chat("par-b"), chat("par-c"));
    // With full access: tabs of one browser with the same logins.
    set_browser_panel_profile(Some(profile.clone()));
    for ctx in [&a, &b] {
        allow_user_browser(&ctx.session_id, true);
        let url = format!("{base}/{}", ctx.session_id);
        open_user_browser(ctx, Some(&url), Arc::clone(&allow))
            .await
            .expect("open");
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    let (ra, rb) = tokio::join!(work(a.clone(), "a"), work(b.clone(), "b"));
    assert_eq!((ra.0.as_str(), ra.1), ("/par-a seen=1", "a".repeat(25)));
    assert_eq!((rb.0.as_str(), rb.1), ("/par-b seen=1", "b".repeat(25)));
    assert!(ra.3 > ra.2 && rb.3 > rb.2, "a page is not drawn");
    // Going on stays in the own tab.
    let next = format!("{base}/next");
    let key = open_user_browser(&b, Some(&next), Arc::clone(&allow))
        .await
        .expect("go on");
    assert_eq!(key, "par-b");
    assert_eq!(web_browser_tabs("shared").await.expect("tabs").len(), 2);
    // The user closes the tab of the second chat: it gets a new one.
    let target = lookup_web_browser("par-b")
        .expect("b")
        .lock()
        .await
        .active_target_id
        .clone();
    web_browser_close_tab("shared", &target)
        .await
        .expect("close");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(get_owned_session(&b, "par-b").await.is_err(), "tab is gone");
    open_user_browser(&b, Some(&next), Arc::clone(&allow))
        .await
        .expect("again");
    // Without full access: a private browser of its own.
    let url = format!("{base}/par-c");
    web_browser_open_as("par-c", "par-c", Some(&url), None, 1280, 800, allow)
        .await
        .expect("private");
    remember_last_browser_session(&c, "par-c");
    let (ra, rc) = tokio::join!(work(a, "x"), work(c, "c"));
    assert!(ra.1.ends_with(&"x".repeat(25)), "{}", ra.1);
    assert_eq!((rc.0.as_str(), rc.1), ("/par-c seen=1", "c".repeat(25)));
    for key in ["par-b", "par-c", "shared"] {
        close_browser_session(key).await;
    }
    set_browser_panel_profile(None);
    let _ = std::fs::remove_dir_all(profile);
}
