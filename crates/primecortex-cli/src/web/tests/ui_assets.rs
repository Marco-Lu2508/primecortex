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
        assert!(
            res.headers()
                .get("cache-control")
                .unwrap()
                .to_str()
                .unwrap()
                == "no-cache",
            "{path} cache-control"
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
    // sanitize.js carries the completed escapeHtml + URL-parser
    // safeUrl (C11 regression pin); markdown.js imports both from it.
    let san = client
        .get(format!("{base}/ui/js/sanitize.js"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(san.contains("&#39;"), "escapeHtml escapes single quote");
    assert!(san.contains("&#96;"), "escapeHtml escapes backtick");
    assert!(san.contains("function safeUrl"), "safeUrl present");
    assert!(
        san.contains("new URL("),
        "safeUrl validates with the URL parser"
    );
    assert!(
        md.contains("from \"./sanitize.js\""),
        "markdown.js imports the sanitizers"
    );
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

/// Collect every served-type file (`.js`, `.css`) below `dir`,
/// relative to `ui_root` with `/` separators.
fn collect_served_files(dir: &std::path::Path, ui_root: &std::path::Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_served_files(&path, ui_root, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("js" | "css")
        ) {
            let rel = path.strip_prefix(ui_root).unwrap();
            out.push(
                rel.components()
                    .map(|c| c.as_os_str().to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

#[test]
fn ui_asset_table_matches_ui_tree() {
    use crate::web::routes::assets::UI_ASSETS;
    use std::collections::BTreeSet;

    let ui_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/web/ui");
    let mut files = Vec::new();
    collect_served_files(&ui_root, &ui_root, &mut files);
    let on_disk: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let in_table: BTreeSet<&str> = UI_ASSETS.iter().map(|a| a.0).collect();

    let missing: Vec<&&str> = on_disk.difference(&in_table).collect();
    assert!(
        missing.is_empty(),
        "served files missing from table: {missing:?}"
    );
    let orphan: Vec<&&str> = in_table.difference(&on_disk).collect();
    assert!(
        orphan.is_empty(),
        "table entries without a file: {orphan:?}"
    );
    assert_eq!(on_disk.len(), in_table.len(), "table/file count");
    for entry in UI_ASSETS {
        assert!(!entry.2.is_empty(), "{} body non-empty", entry.0);
    }

    // Font table (W2 item 6): every file under ui/fonts/ is
    // served, and every font-table entry has its file.
    use crate::web::routes::assets::UI_FONT_ASSETS;
    let fonts_dir = ui_root.join("fonts");
    let mut font_files: BTreeSet<String> = BTreeSet::new();
    for entry in std::fs::read_dir(&fonts_dir).unwrap() {
        let entry = entry.unwrap();
        font_files.insert(format!(
            "fonts/{}",
            entry.file_name().to_string_lossy().into_owned()
        ));
    }
    let font_refs: BTreeSet<String> = UI_FONT_ASSETS.iter().map(|a| a.0.to_owned()).collect();
    assert_eq!(
        font_files, font_refs,
        "font files on disk must match UI_FONT_ASSETS"
    );
    for entry in UI_FONT_ASSETS {
        assert!(!entry.2.is_empty(), "{} body non-empty", entry.0);
    }
}
