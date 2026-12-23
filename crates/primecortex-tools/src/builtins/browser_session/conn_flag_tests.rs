//! Regression tests for the shared Fetch SSRF flag (one source of
//! truth): after `CdpConn::spawn`, flipping the shared flag must
//! change the next `Fetch.requestPaused` verdict. Fake CDP websocket
//! on loopback only — no Chromium. Against the old by-value capture
//! the flip-after-spawn round trips stay `Fetch.failRequest`.
use super::*;

struct FakeCdp {
    send_tx: mpsc::UnboundedSender<String>,
    reply_rx: mpsc::UnboundedReceiver<String>,
    server_task: tokio::task::JoinHandle<()>,
}

/// Start a one-connection fake CDP server: the test sends strings
/// (e.g. `Fetch.requestPaused`) and collects the client's replies.
async fn start_fake_cdp() -> (String, FakeCdp) {
    use futures::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake cdp");
    let addr = listener.local_addr().expect("fake cdp addr");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    let (reply_tx, reply_rx) = mpsc::unbounded_channel::<String>();
    let server_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        loop {
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(txt))) => {
                        let _ = reply_tx.send(txt.to_string());
                    }
                    _ => break,
                },
                cmd = cmd_rx.recv() => match cmd {
                    Some(txt) => {
                        if ws.send(Message::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    });
    (
        format!("ws://{addr}/devtools/page/fake"),
        FakeCdp {
            send_tx: cmd_tx,
            reply_rx,
            server_task,
        },
    )
}

/// Send one `Fetch.requestPaused` for `url` and return the reader's
/// reply (the next text frame the client sends back).
async fn request_paused(fake: &mut FakeCdp, request_id: &str, url: &str) -> serde_json::Value {
    let req = serde_json::json!({
        "method": "Fetch.requestPaused",
        "params": { "requestId": request_id, "request": { "url": url } }
    });
    fake.send_tx
        .send(req.to_string())
        .expect("send requestPaused");
    let reply = tokio::time::timeout(Duration::from_secs(5), fake.reply_rx.recv())
        .await
        .expect("reader reply within budget")
        .expect("reply channel open");
    serde_json::from_str(&reply).expect("reply is json")
}

fn assert_continued(reply: &serde_json::Value) {
    assert_eq!(
        reply.get("method").and_then(|v| v.as_str()),
        Some("Fetch.continueRequest"),
        "allowed loopback request must continue: {reply}"
    );
}

fn assert_blocked(reply: &serde_json::Value) {
    assert_eq!(
        reply.get("method").and_then(|v| v.as_str()),
        Some("Fetch.failRequest"),
        "blocked loopback request must fail: {reply}"
    );
    assert_eq!(
        reply
            .pointer("/params/errorReason")
            .and_then(|v| v.as_str()),
        Some("Aborted"),
        "blocked request aborts: {reply}"
    );
}

#[tokio::test]
async fn fetch_guard_flag_flip_after_spawn_changes_verdict() {
    let flag = allow_private_fetch_flag(false);
    let (ws_url, mut fake) = start_fake_cdp().await;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect fake cdp");
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: "https://example.invalid/".to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let conn = CdpConn::spawn(
        ws,
        frame_tx,
        meta_tx,
        diagnostics,
        Arc::clone(&flag),
        Arc::new(PrivateOriginAllowlist::default()),
    );

    // Production default at spawn: loopback target is blocked.
    let reply = request_paused(&mut fake, "req-1", "http://127.0.0.1:9/x").await;
    assert_blocked(&reply);

    // Flip AFTER spawn — the exact step the old by-value capture
    // ignored. This store is what `set_allow_private_fetch` performs.
    flag.store(true, Ordering::Release);
    let reply = request_paused(&mut fake, "req-2", "http://127.0.0.1:9/x").await;
    assert_continued(&reply);

    // Flip back: blocked again.
    flag.store(false, Ordering::Release);
    let reply = request_paused(&mut fake, "req-3", "http://127.0.0.1:9/x").await;
    assert_blocked(&reply);

    drop(conn);
    fake.server_task.abort();
}

#[tokio::test]
async fn session_setter_flips_the_reader_guard() {
    let _guard = fake_shared_lock().lock().await;
    let (ws_url, mut fake) = start_fake_cdp().await;
    plant_fake_shared_session(&ws_url)
        .await
        .expect("plant fake shared session");
    let arc = lookup_web_browser("shared").expect("lookup planted session");
    {
        let sess = arc.lock().await;
        assert!(
            !sess.allow_private_fetch(),
            "planted session starts blocked"
        );
        sess.set_allow_private_fetch(true);
        assert!(sess.allow_private_fetch(), "getter sees the setter flip");
    }
    // The planted session's reader shares the flag: now allowed.
    let reply = request_paused(&mut fake, "req-session-1", "http://127.0.0.1:9/x").await;
    assert_continued(&reply);
    {
        let sess = arc.lock().await;
        sess.set_allow_private_fetch(false);
    }
    let reply = request_paused(&mut fake, "req-session-2", "http://127.0.0.1:9/x").await;
    assert_blocked(&reply);
    let _ = web_browser_close("shared");
    fake.server_task.abort();
}

/// Item 6: with the production flag off, the reader allows only
/// the exact allowlisted origin — other ports and the `localhost`
/// spelling of the same service stay blocked.
#[tokio::test]
async fn fetch_guard_honours_exact_origin_allowlist() {
    let flag = allow_private_fetch_flag(false);
    let allowlist =
        Arc::new(PrivateOriginAllowlist::from_origin("http://127.0.0.1:9").expect("origin parses"));
    let (ws_url, mut fake) = start_fake_cdp().await;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect fake cdp");
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: "https://example.invalid/".to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let conn = CdpConn::spawn(
        ws,
        frame_tx,
        meta_tx,
        diagnostics,
        Arc::clone(&flag),
        allowlist,
    );

    let reply = request_paused(&mut fake, "req-allow-1", "http://127.0.0.1:9/x").await;
    assert_continued(&reply);
    // Redirect-style hop to a different private origin: blocked.
    let reply = request_paused(&mut fake, "req-allow-2", "http://127.0.0.1:10/x").await;
    assert_blocked(&reply);
    let reply = request_paused(&mut fake, "req-allow-3", "http://localhost:9/x").await;
    assert_blocked(&reply);

    drop(conn);
    fake.server_task.abort();
}

/// A page of an agent's tab waits for the answer to "may the agent open
/// this site?"; "once" holds until the next turn.
#[tokio::test]
async fn a_page_waits_for_the_persons_answer() {
    use crate::builtins::browser_data::BrowserDataStore;
    use crate::builtins::browser_perm::{answer, check_slot, forget_once};
    let store = BrowserDataStore::in_memory();
    let policy = fetch_policy::FetchPolicy::with_store("waits", store.clone());
    let (ws_url, mut fake) = start_fake_cdp().await;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect fake cdp");
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: String::new(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let conn = CdpConn::spawn_with_policy(
        ws,
        frame_tx,
        meta_tx,
        Arc::new(Mutex::new(std::collections::VecDeque::new())),
        allow_private_fetch_flag(false),
        Arc::new(PrivateOriginAllowlist::default()),
        policy,
    );
    let (asked_tx, mut asked) = mpsc::unbounded_channel::<oneshot::Sender<String>>();
    let _asker = crate::builtins::browser_perm::test_asker(Arc::new(move |q| {
        let (tx, rx) = oneshot::channel();
        // Tests running at the same time get no answer.
        if q.session_id == "waits" {
            assert_eq!(q.slot, "browse");
            let _ = asked_tx.send(tx);
        }
        Box::pin(async move { rx.await.unwrap_or_default() })
    }))
    .await;
    let page = |id: &str, frame: &str, host: &str| {
        serde_json::json!({
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": id, "frameId": frame, "resourceType": "Document",
                "request": { "url": format!("https://{host}/"), "method": "GET" }
            }
        })
        .to_string()
    };
    let send = |text: String| fake.send_tx.send(text).expect("send");
    send(page("r1", "main", "93.184.216.34"));
    let reply_to = asked.recv().await.expect("asked");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), fake.reply_rx.recv())
            .await
            .is_err(),
        "nothing is decided before the answer"
    );
    let _ = reply_to.send(answer::ONCE.to_owned());
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_continued(&serde_json::from_str(&reply).expect("json"));

    // The same site again: no second card.
    send(page("r2", "main", "93.184.216.34"));
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_continued(&serde_json::from_str(&reply).expect("json"));

    // A page of the private network is a question too, not a dead end;
    // what other pages load from there stays blocked.
    send(page("r2b", "main", "192.168.1.1"));
    let reply_to = asked.recv().await.expect("asked about the router");
    let _ = reply_to.send(answer::ONCE.to_owned());
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_continued(&serde_json::from_str(&reply).expect("json"));
    assert_blocked(&request_paused(&mut fake, "r2c", "http://192.168.1.2/x.js").await);
    let send = |text: String| fake.send_tx.send(text).expect("send");

    // A frame inside the page is not asked about.
    send(r#"{"method":"Page.frameAttached","params":{"frameId":"ad"}}"#.to_owned());
    send(page("r3", "ad", "93.184.216.35"));
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_continued(&serde_json::from_str(&reply).expect("json"));

    // Next turn: asked again. A stopped turn refuses without blocking.
    forget_once("waits");
    send(page("r4", "main", "93.184.216.34"));
    drop(asked.recv().await.expect("asked again"));
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_blocked(&serde_json::from_str(&reply).expect("json"));
    let again = tokio::spawn({
        let store = store.clone();
        async move { check_slot(&store, "waits", "browse", "93.184.216.34", "", false).await }
    });
    let reply_to = asked.recv().await.expect("still asks");
    let _ = reply_to.send(answer::DECLINE.to_owned());
    assert!(!again.await.expect("task"));
    send(page("r5", "main", "93.184.216.34"));
    let reply = fake.reply_rx.recv().await.expect("reply");
    assert_blocked(&serde_json::from_str(&reply).expect("json"));
    drop(conn);
    fake.server_task.abort();
}

/// Files wait for the person like pages do; a file the page made itself
/// is cancelled until they agree.
#[tokio::test]
async fn a_download_of_the_agent_waits_for_the_persons_answer() {
    use crate::builtins::browser_data::BrowserDataStore;
    use crate::builtins::browser_perm::answer;
    let store = BrowserDataStore::in_memory();
    store.update(|d| {
        d.permissions
            .apply_answer("bad.example", "download", "block", "decline");
    });
    let policy = fetch_policy::FetchPolicy::with_store("downloads", store.clone());
    let (ws_url, mut fake) = start_fake_cdp().await;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect fake cdp");
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: "https://page.example/".to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let conn = CdpConn::spawn_with_policy(
        ws,
        frame_tx,
        meta_tx,
        Arc::new(Mutex::new(std::collections::VecDeque::new())),
        allow_private_fetch_flag(false),
        Arc::new(PrivateOriginAllowlist::default()),
        policy,
    );
    let (asked_tx, mut asked) = mpsc::unbounded_channel::<(String, oneshot::Sender<String>)>();
    let _asker = crate::builtins::browser_perm::test_asker(Arc::new(move |q| {
        let (tx, rx) = oneshot::channel();
        if q.session_id == "downloads" {
            assert_eq!(q.slot, "download");
            let _ = asked_tx.send((q.host, tx));
        }
        Box::pin(async move { rx.await.unwrap_or_default() })
    }))
    .await;
    let response = |host: &str, name: &str, value: &str| {
        serde_json::json!({
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": "r", "frameId": "main", "resourceType": "Document",
                "request": { "url": format!("https://{host}/x"), "method": "GET" },
                "responseStatusCode": 200,
                "responseHeaders": [{ "name": name, "value": value }]
            }
        })
        .to_string()
    };
    let attached = "attachment; filename=\"a.txt\"";
    let begins = |url: &str| {
        serde_json::json!({
            "method": "Page.downloadWillBegin",
            "params": { "guid": "g", "url": url, "suggestedFilename": "a.txt" }
        })
        .to_string()
    };
    let send = |text: String| fake.send_tx.send(text).expect("send");
    let json = |text: Option<String>| -> serde_json::Value {
        serde_json::from_str(&text.expect("reply")).expect("json")
    };

    send(response("page.example", "Content-Type", "text/html"));
    assert_continued(&json(fake.reply_rx.recv().await));
    send(response("bad.example", "Content-Disposition", attached));
    assert_blocked(&json(fake.reply_rx.recv().await));

    send(response("files.example", "content-disposition", attached));
    let (host, reply_to) = asked.recv().await.expect("asked");
    assert_eq!(host, "files.example");
    let _ = reply_to.send(answer::ONCE.to_owned());
    assert_continued(&json(fake.reply_rx.recv().await));

    // Agreed a moment ago: the browser may start, the next reply belongs
    // to the file the page made itself.
    send(begins("https://files.example/x"));
    send(begins("blob:https://page.example/1"));
    let cancel = json(fake.reply_rx.recv().await);
    assert_eq!(cancel["method"], "Browser.cancelDownload");
    let (host, reply_to) = asked.recv().await.expect("asked about the page");
    assert_eq!(host, "page.example");
    let _ = reply_to.send(answer::SITE.to_owned());
    let again = json(fake.reply_rx.recv().await);
    assert_eq!(again["method"], "Runtime.evaluate", "started again");
    send(begins("blob:https://page.example/2"));
    send(response("page.example", "Content-Type", "text/html"));
    assert_continued(&json(fake.reply_rx.recv().await));
    drop(conn);
    fake.server_task.abort();
}

/// In the user's own browser their home server loads; reading it is
/// refused to the agent instead (`guard_page`).
#[tokio::test]
async fn the_users_own_tab_reaches_their_network() {
    for (own, method) in [
        (false, "Fetch.failRequest"),
        (true, "Fetch.continueRequest"),
    ] {
        let policy = fetch_policy::FetchPolicy::default();
        if own {
            policy.mark_own_browser();
        }
        let (ws_url, mut fake) = start_fake_cdp().await;
        let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .expect("connect fake cdp");
        let (frame_tx, _) = watch::channel(None);
        let (meta_tx, _) = watch::channel(BrowserPageMeta {
            url: String::new(),
            title: String::new(),
            width: 1280,
            height: 800,
        });
        let conn = CdpConn::spawn_with_policy(
            ws,
            frame_tx,
            meta_tx,
            Arc::new(Mutex::new(std::collections::VecDeque::new())),
            allow_private_fetch_flag(false),
            Arc::new(PrivateOriginAllowlist::default()),
            policy,
        );
        let reply = request_paused(&mut fake, "r", "http://192.168.1.1/").await;
        assert_eq!(reply["method"], method, "own browser: {own}");
        drop(conn);
        fake.server_task.abort();
    }
}
