//! T6 asset-route tests: the split UI shell and every embedded
//! CSS/JS module are served with the right content type, and the
//! shell contains no inline script or inline event handlers.

use super::*;

async fn serve_ui() -> (String, tokio::task::JoinHandle<()>) {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let state = Arc::new(WebState::new(store, runner, "fake", "m", None, "/tmp"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    (format!("http://{addr}"), srv)
}

#[tokio::test]
async fn ui_shell_and_assets_served_with_content_types() {
    let (base, srv) = serve_ui().await;
    let client = reqwest::Client::new();

    let shell = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(shell.status(), 200);
    assert!(
        shell
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let html = shell.text().await.unwrap();
    // Module entry + stylesheets, no inline script/handlers (C11/T6).
    assert!(html.contains(r#"src="/ui/js/main.js""#), "module entry");
    assert!(html.contains(r#"href="/ui/app.css""#), "app.css link");
    assert!(!html.contains("<script>"), "no inline script block");
    assert!(!html.contains("onclick="), "no inline handlers in shell");

    for (path, ctype) in [
        ("/ui/js/main.js", "text/javascript"),
        ("/ui/js/state.js", "text/javascript"),
        ("/ui/js/markdown.js", "text/javascript"),
        ("/ui/app.css", "text/css"),
        ("/ui/css/views.css", "text/css"),
    ] {
        let res = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert!(
            res.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(ctype),
            "{path} content type"
        );
        let body = res.text().await.unwrap();
        assert!(!body.is_empty(), "{path} non-empty");
        assert!(!body.contains(" Dev"), "no marker");
    }

    // markdown.js carries the completed escapeHtml (C11 regression pin).
    let md = client
        .get(format!("{base}/ui/js/markdown.js"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(md.contains("&#39;"), "escapeHtml escapes single quote");
    assert!(md.contains("&#96;"), "escapeHtml escapes backtick");
    assert!(md.contains("function safeUrl"), "safeUrl present");
    assert!(
        !md.contains("onclick="),
        "no inline handlers in markdown.js"
    );

    // Unknown asset / traversal: allowlist match only -> 404.
    for path in ["/ui/js/nope.js", "/ui/%2e%2e%2fmod.rs", "/ui/../mod.rs"] {
        let res = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(res.status(), 404, "{path}");
    }

    srv.abort();
}

#[tokio::test]
async fn ui_shell_has_no_inline_script_style_or_handlers() {
    assert!(!INDEX_HTML.contains("onclick="));
    assert!(!INDEX_HTML.contains("<style>"));
    assert!(!INDEX_HTML.contains("<script>"));
    assert!(INDEX_HTML.contains(r#"type="module""#));
}
