//! Repeated-open digest cache (W5 T34): same URL re-opened on
//! an unchanged page costs no navigation; a submit clears the
//! cache; changed page text invalidates by hash revalidation.
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::*;

const PAGE_URL: &str = "https://example.com/start";

async fn open_once(ctx: &ToolContext) -> ToolOutput {
    run_tool_timeout(BrowserRunTool.run(
        ctx,
        serde_json::json!({"actions": [{"type": "open", "url": PAGE_URL}]}),
    ))
    .await
    .expect("open output")
}

#[tokio::test]
async fn repeated_open_reuses_cached_digest_without_navigation() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, state) = plant_run_fake("t34-cache-hit", FakeCfg::default()).await;
    let first = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "open", "url": PAGE_URL}]}),
    ))
    .await
    .expect("first open");
    assert_eq!(first.content["ok"], true, "{}", first.content);
    assert_eq!(
        first.content["actions"][0].get("cached"),
        None,
        "{}",
        first.content
    );
    assert_eq!(state.lock().expect("state").navigations.len(), 1);

    // BEFORE: a second full open = 1 more navigation/reload.
    // AFTER: cache hit, zero navigations, cached digest returned.
    let second = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "open", "url": PAGE_URL}]}),
    ))
    .await
    .expect("second open");
    assert_eq!(
        second.content["actions"][0]["cached"], true,
        "{}",
        second.content
    );
    assert_eq!(
        state.lock().expect("state").navigations.len(),
        1,
        "no reload on cache hit"
    );
    assert!(
        second.content["extraction"]["digest"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("Hello page")),
        "cached digest returned: {}",
        second.content
    );
    let _ = close_browser_session("t34-cache-hit").await;
}

#[tokio::test]
async fn submit_clears_digest_cache() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, state) = plant_run_fake("t34-cache-submit", FakeCfg::default()).await;
    let opened = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "open", "url": PAGE_URL}, {"type": "extract", "kind": "text"}]}),
    ))
    .await
    .expect("open");
    assert_eq!(opened.content["ok"], true, "{}", opened.content);
    assert_eq!(state.lock().expect("state").navigations.len(), 1);

    let submitted = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "submit", "text": "Reserve"}]}),
    ))
    .await
    .expect("submit");
    assert_eq!(submitted.content["ok"], true, "{}", submitted.content);

    // Cache cleared by the mutating submit: re-open navigates again.
    let reopened = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "open", "url": PAGE_URL}]}),
    ))
    .await
    .expect("reopen");
    assert_eq!(
        reopened.content["actions"][0].get("cached"),
        None,
        "{}",
        reopened.content
    );
    assert_eq!(
        state.lock().expect("state").navigations.len(),
        2,
        "full reload after clear"
    );
    let _ = close_browser_session("t34-cache-submit").await;
}

#[tokio::test]
async fn changed_page_text_invalidates_cached_digest() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec![
            "Version one".to_owned(),
            "Version one".to_owned(),
            "Version two".to_owned(),
        ],
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("t34-cache-changed", cfg).await;
    let first = open_once(&ctx).await;
    assert_eq!(first.content["actions"][0].get("cached"), None);
    let second = open_once(&ctx).await;
    assert_eq!(
        second.content["actions"][0]["cached"], true,
        "unchanged text hits cache"
    );
    assert_eq!(state.lock().expect("state").navigations.len(), 1);
    let third = open_once(&ctx).await;
    assert_eq!(
        third.content["actions"][0].get("cached"),
        None,
        "changed text must miss: {}",
        third.content
    );
    assert_eq!(
        state.lock().expect("state").navigations.len(),
        2,
        "changed page reloads"
    );
    let _ = close_browser_session("t34-cache-changed").await;
}
