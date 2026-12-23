//! The person's permissions against a real Chromium: a download waits,
//! nothing reads a site while they sign in there, and pages of their own
//! network work like any other.
use super::*;
use crate::builtins::browser_data::{BrowserDataStore, set_shared_store};
use crate::builtins::browser_perm::{PermQuestion, answer, test_asker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "permission-fixture";
const PAGE: &str = r#"<!doctype html><title>Files</title>
<a id=sent href=/file>sent as a file</a>
<a id=named href=/plain download=named.txt>saved by the link</a>
<button onclick="document.title='was sent'">Send now</button>
<a id=made>made by the page</a><input type=password>
<script>made.href=URL.createObjectURL(new Blob(["made"]));made.download="made.txt"</script>"#;

async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (head, body) = if request.starts_with("GET /file ") {
                    (
                        "text/plain\r\nContent-Disposition: attachment; filename=sent.txt",
                        "sent",
                    )
                } else if request.starts_with("GET /plain ") {
                    ("text/plain", "named")
                } else {
                    ("text/html", PAGE)
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

async fn click(id: &str) {
    let arc = lookup_web_browser(KEY).expect("session");
    let mut sess = arc.lock().await;
    eval_string(
        &mut sess,
        &format!("document.getElementById('{id}').click(), 'ok'"),
    )
    .await;
}

async fn appears(file: &std::path::Path) -> bool {
    for _ in 0..40 {
        if file.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
#[ignore = "needs a real Chromium binary via PRIMECORTEX_CHROMIUM env var"]
async fn downloads_and_sign_in_wait_for_the_person() {
    if std::env::var("PRIMECORTEX_CHROMIUM").map_or(true, |v| v.trim().is_empty()) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("pc-down-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let store = BrowserDataStore::in_memory();
    store.update(|d| {
        d.download_dir = dir.to_string_lossy().into_owned();
        d.permissions
            .apply_answer("127.0.0.1", "browse", "allow", "site");
    });
    set_shared_store(Some(store));
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: KEY.into(),
    };
    let (asked_tx, mut asked) =
        mpsc::unbounded_channel::<(PermQuestion, oneshot::Sender<String>)>();
    let _asker = test_asker(Arc::new(move |q| {
        let (tx, rx) = oneshot::channel();
        let _ = asked_tx.send((q, tx));
        Box::pin(async move { rx.await.unwrap_or_default() })
    }))
    .await;
    let base = site().await;
    let profile = ephemeral_profile_dir();
    launch_isolated_session(
        &ctx,
        KEY,
        false,
        profile.clone(),
        Some(profile),
        Some(base.clone()),
        None,
        Arc::new(PrivateOriginAllowlist::from_origin(&base).expect("origin")),
    )
    .await
    .expect("launch");

    for (id, file) in [
        ("sent", "sent.txt"),
        ("named", "named.txt"),
        ("made", "made.txt"),
    ] {
        crate::builtins::browser_perm::forget_once(KEY);
        click(id).await;
        let (q, reply_to) = tokio::time::timeout(Duration::from_secs(10), asked.recv())
            .await
            .unwrap_or_else(|_| panic!("{id}: nobody was asked"))
            .expect("question");
        assert_eq!(
            (q.slot.as_str(), q.host.as_str()),
            ("download", "127.0.0.1"),
            "{id}"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!dir.join(file).exists(), "{id}: saved before the answer");
        let _ = reply_to.send(answer::ONCE.to_owned());
        assert!(
            appears(&dir.join(file)).await,
            "{id}: not saved after the yes"
        );
    }

    // Sign in: the call waits, and other tools see nothing meanwhile.
    let handoff = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            crate::builtins::browser_cua::BrowserCuaTool
                .run(
                    &ctx,
                    serde_json::json!({ "session": KEY, "actions": [{ "type": "mark_handoff" }] }),
                )
                .await
        }
    });
    let (q, reply_to) = tokio::time::timeout(Duration::from_secs(10), asked.recv())
        .await
        .expect("asked to sign in")
        .expect("question");
    assert_eq!(q.slot, "signin");
    let peek = BrowserSnapshotTool
        .run(&ctx, serde_json::json!({ "session": KEY }))
        .await;
    assert!(
        matches!(peek, Err(PrimeCortexError::PermissionDenied(_))),
        "read during the sign-in: {peek:?}"
    );
    let _ = reply_to.send(answer::ONCE.to_owned());
    let done = handoff
        .await
        .expect("task")
        .expect("cua")
        .content
        .to_string();
    assert!(done.contains("the person is done"), "{done}");
    assert!(
        BrowserSnapshotTool
            .run(&ctx, serde_json::json!({ "session": KEY }))
            .await
            .is_ok()
    );
    close_browser_session(KEY).await;
    set_shared_store(None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// No fixed origin is given here: only the access mode or a yes opens the
/// home server.
#[tokio::test]
#[ignore = "needs a real Chromium binary via PRIMECORTEX_CHROMIUM env var"]
async fn a_home_server_works_like_any_other_page() {
    if std::env::var("PRIMECORTEX_CHROMIUM").map_or(true, |v| v.trim().is_empty()) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("pc-home-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let questions = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&questions);
    let _asker = test_asker(Arc::new(move |q| {
        seen.lock().expect("seen").push(q.slot);
        Box::pin(async { answer::ONCE.to_owned() })
    }))
    .await;
    let store = BrowserDataStore::in_memory();
    store.update(|d| d.download_dir = dir.to_string_lossy().into_owned());
    set_shared_store(Some(store));
    let base = site().await;
    for (chat, full, expected) in [
        ("home-full-real", true, vec![]),
        (
            "home-ask-real",
            false,
            vec!["browse", "confirm", "download"],
        ),
    ] {
        let _ = std::fs::remove_file(dir.join("sent.txt"));
        questions.lock().expect("questions").clear();
        allow_user_browser(chat, full);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: chat.into(),
        };
        let steps = serde_json::json!({ "session": chat, "actions": [
            { "type": "click", "text": "Send now" },
            { "type": "click", "text": "sent as a file" },
        ]});
        let opened = BrowserOpenTool
            .run(&ctx, serde_json::json!({ "session": chat, "url": base }))
            .await
            .expect("open");
        assert!(opened.content.to_string().contains("Files"), "{opened:?}");
        let ran = BrowserRunTool.run(&ctx, steps).await.expect("run");
        assert!(appears(&dir.join("sent.txt")).await, "{chat}: {ran:?}");
        let arc = lookup_web_browser(chat).expect("session");
        let title = eval_string(&mut *arc.lock().await, "document.title").await;
        assert_eq!(title.as_deref(), Some("was sent"), "{chat}: {ran:?}");
        assert_eq!(*questions.lock().expect("questions"), expected, "{chat}");
        close_browser_session(chat).await;
        allow_user_browser(chat, false);
    }
    set_shared_store(None);
    let _ = std::fs::remove_dir_all(&dir);
}
