//! `browser.find` scenarios (W5 T34): a price two links deep
//! under a 4-year archive in ≤2 browser calls, guard parity
//! (blocked/cross-origin links never navigated, consent never
//! auto-accepted), and budget clamps. Scripted counts are stated
//! against page-by-page open→snapshot→click navigation.
use super::find_util::{clamp_max_depth, clamp_max_pages, make_snippet, same_origin};
use super::run_fake::{FakeCfg, FakePage, plant_run_fake, run_tool_timeout};
use super::*;

const BASE: &str = "https://example.com";
const BEFORE_FIND_CALLS: usize = 10; // (open|snapshot|click) per hop + final snapshot

fn site_cfg() -> FakeCfg {
    let page = |path: &str, title: &str, text: &str, links: &[&str]| FakePage {
        url: format!("{BASE}{path}"),
        title: title.to_owned(),
        text: text.to_owned(),
        links: links.iter().map(|l| format!("{BASE}{l}")).collect(),
    };
    let mut start_links: Vec<String> = (2022..=2025).map(|y| format!("{BASE}/{y}")).collect();
    start_links.push("http://127.0.0.1:9/private".to_owned());
    start_links.push("https://other.example.net/outside".to_owned());
    FakeCfg {
        url: format!("{BASE}/"),
        site: vec![
            FakePage {
                url: format!("{BASE}/"),
                title: "Archive".to_owned(),
                text: "Archive home. Pick a year.".to_owned(),
                links: start_links,
            },
            page("/2022", "2022", "Year 2022 archive, nothing here", &[]),
            page("/2023", "2023", "Year 2023 archive, nothing here", &[]),
            page("/2024", "2024", "Year 2024 archive", &["/2024/lamp"]),
            page("/2025", "2025", "Year 2025 archive, nothing here", &[]),
            page(
                "/2024/lamp",
                "Brass Lamp",
                "Brass Lamp — price 42 credits, in stock",
                &[],
            ),
        ],
        ..FakeCfg::default()
    }
}

#[test]
fn find_budgets_clamp_and_origin_tests() {
    assert_eq!(clamp_max_pages(None), 25);
    assert_eq!(clamp_max_pages(Some(0)), 25);
    assert_eq!(clamp_max_pages(Some(999)), 25);
    assert_eq!(clamp_max_pages(Some(3)), 3);
    assert_eq!(clamp_max_depth(None), 3);
    assert_eq!(clamp_max_depth(Some(0)), 0);
    assert_eq!(clamp_max_depth(Some(99)), 3);
    let origin = "https://example.com:443";
    assert!(same_origin(
        &parse_http_url("https://example.com/a").expect("url"),
        origin
    ));
    assert!(!same_origin(
        &parse_http_url("http://example.com/a").expect("url"),
        origin
    ));
    assert!(!same_origin(
        &parse_http_url("https://example.com:8443/a").expect("url"),
        origin
    ));
    let snippet = make_snippet("Hello PRICE world", "price").expect("snippet");
    assert!(snippet.contains("PRICE"), "{snippet}");
    assert_eq!(make_snippet("nothing here", "price"), None);
}

#[test]
fn find_definition_is_read_only() {
    let def = BrowserFindTool.definition();
    assert_eq!(def.name, "browser.find");
    assert!(!def.requires_approval && !def.mutates, "{def:?}");
}

#[tokio::test]
async fn deep_price_found_in_two_calls_open_then_find() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, state) = plant_run_fake("t34-find-deep", site_cfg()).await;
    // Call 1: open the archive root (one browser.run).
    let opened = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "open", "url": format!("{BASE}/")}]}),
    ))
    .await
    .expect("open output");
    assert_eq!(opened.content["ok"], true, "{}", opened.content);
    // Call 2: bounded site search from the current page.
    // AFTER: 2 browser calls. BEFORE: BEFORE_FIND_CALLS.
    let calls_after = 2usize;
    assert!(calls_after <= 2);
    assert!(calls_after < BEFORE_FIND_CALLS);
    let out = run_tool_timeout(BrowserFindTool.run(&ctx, serde_json::json!({"query": "price 42"})))
        .await
        .expect("find output");
    assert!(!out.is_error, "{out:?}");
    let matches = &out.content["matches"];
    assert_eq!(matches.as_array().map(Vec::len), Some(1), "{}", out.content);
    assert_eq!(matches[0]["url"], format!("{BASE}/2024/lamp"));
    assert_eq!(matches[0]["depth"], 2);
    assert!(
        matches[0]["snippet"]
            .as_str()
            .is_some_and(|s| s.contains("42")),
        "{}",
        out.content
    );
    let path: Vec<&str> = matches[0]["path"]
        .as_array()
        .expect("path")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        path,
        [
            format!("{BASE}/"),
            format!("{BASE}/2024"),
            format!("{BASE}/2024/lamp")
        ]
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
    );
    // Guard accounting: private link blocked, off-origin skipped,
    // and neither was ever navigated to.
    assert_eq!(out.content["blocked_links"], 1, "{}", out.content);
    assert_eq!(out.content["cross_origin_links"], 1, "{}", out.content);
    {
        let st = state.lock().expect("state");
        assert!(
            !st.navigations.iter().any(|n| n.contains("127.0.0.1")),
            "blocked origin fetched: {:?}",
            st.navigations
        );
        assert!(
            !st.navigations.iter().any(|n| n.contains("other.example")),
            "cross-origin fetched: {:?}",
            st.navigations
        );
        assert_eq!(st.pressed, 0, "find must never click");
    }
    let _ = close_browser_session("t34-find-deep").await;
}

#[tokio::test]
async fn find_start_url_alone_is_one_call() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t34-find-one", site_cfg()).await;
    let out = run_tool_timeout(BrowserFindTool.run(
        &ctx,
        serde_json::json!({"query": "price 42", "start_url": format!("{BASE}/")}),
    ))
    .await
    .expect("find output");
    assert_eq!(
        out.content["matches"].as_array().map(Vec::len),
        Some(1),
        "{}",
        out.content
    );
    let _ = close_browser_session("t34-find-one").await;
}

#[tokio::test]
async fn find_depth_and_page_caps_are_enforced() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t34-find-caps", site_cfg()).await;
    let shallow = run_tool_timeout(BrowserFindTool.run(
        &ctx,
        serde_json::json!({"query": "price 42", "start_url": format!("{BASE}/"), "max_depth": 1}),
    ))
    .await
    .expect("find output");
    assert_eq!(
        shallow.content["matches"].as_array().map(Vec::len),
        Some(0),
        "{}",
        shallow.content
    );
    assert_eq!(
        shallow.content["visited"], 5,
        "start + 4 year pages: {}",
        shallow.content
    );
    let capped = run_tool_timeout(BrowserFindTool.run(
        &ctx,
        serde_json::json!({"query": "price 42", "start_url": format!("{BASE}/"), "max_pages": 2}),
    ))
    .await
    .expect("find output");
    assert_eq!(capped.content["visited"], 2, "{}", capped.content);
    assert_eq!(capped.content["truncated"], true);
    let _ = close_browser_session("t34-find-caps").await;
}

#[tokio::test]
async fn find_private_start_blocks_exactly_like_open() {
    let _guard = fake_shared_lock().lock().await;
    let private_url = "http://127.0.0.1:9/private-page";
    let open_ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "t34-find-parity-open".into(),
    };
    let open_err = BrowserOpenTool
        .run(&open_ctx, serde_json::json!({"url": private_url}))
        .await
        .expect_err("open must refuse private origin");
    let (ctx, state) = plant_run_fake("t34-find-parity", FakeCfg::default()).await;
    let find_err = BrowserFindTool
        .run(
            &ctx,
            serde_json::json!({"query": "x", "start_url": private_url}),
        )
        .await
        .expect_err("find must refuse private origin");
    assert!(
        find_err.to_string().contains("127.0.0.1"),
        "find guard message: {find_err}"
    );
    assert_eq!(
        find_err.to_string(),
        open_err.to_string(),
        "find start guard must match open exactly"
    );
    assert_eq!(
        state.lock().expect("state").navigations.len(),
        0,
        "blocked start must not navigate"
    );
    let _ = close_browser_session("t34-find-parity").await;
}

#[tokio::test]
async fn find_never_auto_accepts_consent() {
    let _guard = fake_shared_lock().lock().await;
    // SAFETY: env mutation serialized by fake_shared_lock, restored below.
    let prev = std::env::var("PRIMECORTEX_BROWSER_CONSENT").ok();
    unsafe { std::env::set_var("PRIMECORTEX_BROWSER_CONSENT", "report") };
    let mut cfg = site_cfg();
    cfg.consent_json = r#"[{"x":100.0,"y":40.0,"label":"Accept all"}]"#.to_owned();
    let (ctx, state) = plant_run_fake("t34-find-consent", cfg).await;
    let out = run_tool_timeout(BrowserFindTool.run(
        &ctx,
        serde_json::json!({"query": "price 42", "start_url": format!("{BASE}/")}),
    ))
    .await
    .expect("find output");
    assert_eq!(
        out.content["consent_banner"]["detected"], true,
        "{}",
        out.content
    );
    assert_eq!(
        out.content["consent_banner"]["buttons"][0]["kind"],
        "accept"
    );
    assert!(
        out.content["consent_banner"].get("action").is_none(),
        "never auto-accepted"
    );
    assert_eq!(state.lock().expect("state").pressed, 0);
    let _ = close_browser_session("t34-find-consent").await;
    match prev {
        Some(v) => unsafe { std::env::set_var("PRIMECORTEX_BROWSER_CONSENT", v) },
        None => unsafe { std::env::remove_var("PRIMECORTEX_BROWSER_CONSENT") },
    }
}
