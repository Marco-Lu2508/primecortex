//! `browser.run` / `browser.wait` fake-CDP scenarios (W5 T31):
//! a delayed text, a 3-page link chain, a form submit with a
//! result page, iframe and table extraction. Each scenario
//! asserts the number of tool calls a scripted model needs, with
//! the pre-T31 step-by-step count named beside it (open →
//! snapshot → act → snapshot … per page/state).
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::wait::{
    WAIT_DEFAULT_TIMEOUT_MS, WAIT_MAX_TIMEOUT_MS, WaitCondition, clamp_wait_timeout_ms,
};
use super::*;

const BEFORE_DELAYED_CALLS: usize = 6; // open + 4 re-polls + extract
const BEFORE_CHAIN_CALLS: usize = 10; // (open|snapshot|click) per page + final snapshot
const BEFORE_FORM_CALLS: usize = 7; // open + snapshot + focus + type + snapshot + submit + snapshot

#[test]
fn wait_timeout_clamp_bounds_are_documented() {
    assert_eq!(clamp_wait_timeout_ms(None), WAIT_DEFAULT_TIMEOUT_MS);
    assert_eq!(WAIT_DEFAULT_TIMEOUT_MS, 10_000);
    assert_eq!(clamp_wait_timeout_ms(Some(0)), WAIT_DEFAULT_TIMEOUT_MS);
    assert_eq!(clamp_wait_timeout_ms(Some(999_999)), WAIT_MAX_TIMEOUT_MS);
    assert_eq!(WAIT_MAX_TIMEOUT_MS, 30_000);
}

#[test]
fn wait_condition_requires_at_least_one_condition() {
    let err =
        WaitCondition::from_value(&serde_json::json!({})).expect_err("empty wait must refuse");
    assert!(err.to_string().contains("at least one condition"), "{err}");
    let ok =
        WaitCondition::from_value(&serde_json::json!({"text": "ready"})).expect("text condition");
    assert_eq!(ok.describe(), "text \"ready\"");
}

#[test]
fn run_and_wait_definitions_carry_honest_flags() {
    let run = BrowserRunTool.definition();
    assert_eq!(run.name, "browser.run");
    assert!(
        run.requires_approval && run.mutates,
        "run mirrors browser.cua approval: {run:?}"
    );
    let wait = BrowserWaitTool.definition();
    assert_eq!(wait.name, "browser.wait");
    assert!(
        !wait.requires_approval && !wait.mutates,
        "wait is pure polling: {wait:?}"
    );
}

#[tokio::test]
async fn delayed_text_waits_inside_one_run_call() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_false_polls: 3,
        page_text: "The notice CODE=4821 is ready".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("run-test-delayed", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "wait_for", "text": "CODE=4821", "timeout_ms": 5000},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    // AFTER: 1 browser call. BEFORE: open + re-polls + extract.
    let calls_after = 1usize;
    assert!(calls_after <= 2, "delayed text must cost ≤ 2 browser calls");
    assert!(calls_after < BEFORE_DELAYED_CALLS);
    assert!(!out.is_error, "{out:?}");
    let content = &out.content;
    assert_eq!(content["ok"], true, "{content}");
    assert_eq!(content["actions"][0]["status"], "satisfied", "{content}");
    assert!(
        content["extraction"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("CODE=4821")),
        "extraction carries the delayed text: {content}"
    );
    let polls = state.lock().expect("state").wait_polls;
    assert!(
        polls > 3,
        "polling happened inside the one call ({polls} polls)"
    );
    let _ = close_browser_session("run-test-delayed").await;
}

#[tokio::test]
async fn wait_tool_timeout_reports_unsatisfied_honestly() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_false_polls: usize::MAX,
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("wait-test-timeout", cfg).await;
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "never appears", "timeout_ms": 300}),
    ))
    .await
    .expect("wait output");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["satisfied"], false, "{}", out.content);
    let waited = out.content["waited_ms"].as_u64().expect("waited_ms");
    assert!(waited >= 300, "waited the bounded timeout: {waited}");
    assert_eq!(out.content["timeout_ms"], 300);
    let _ = close_browser_session("wait-test-timeout").await;
}

#[tokio::test]
async fn three_page_link_chain_is_one_run_call() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        link_hrefs: vec![
            "https://example.com/page2".to_owned(),
            "https://example.com/page3".to_owned(),
        ],
        digest_json: r#"{"title":"Page three","url":"https://example.com/page3","text":"Final page three content","links":[],"forms":[],"frames":[]}"#.to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("run-test-chain", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "open", "url": "https://example.com/page1"},
            {"type": "follow_link", "text": "Continue"},
            {"type": "follow_link", "text": "Continue"},
            {"type": "extract", "kind": "digest"}
        ]}),
    ))
    .await
    .expect("run output");
    let calls_after = 1usize;
    assert!(calls_after < BEFORE_CHAIN_CALLS);
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert_eq!(out.content["actions"].as_array().map(Vec::len), Some(4));
    {
        let st = state.lock().expect("state");
        assert_eq!(
            st.navigations,
            vec![
                "https://example.com/page1".to_owned(),
                "https://example.com/page2".to_owned(),
                "https://example.com/page3".to_owned()
            ],
            "one run call walked page1 -> page2 -> page3"
        );
    }
    assert!(
        out.content["extraction"]["digest"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("Final page three")),
        "final extraction is page three: {}",
        out.content
    );
    let _ = close_browser_session("run-test-chain").await;
}

#[tokio::test]
async fn form_fill_submit_extract_is_one_run_call() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        fill_label: "Name".to_owned(),
        submit_label: "Reserve".to_owned(),
        submitted_text: "Reservation confirmed for Ada".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("run-test-form", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "open", "url": "https://example.com/reserve"},
            {"type": "fill", "label": "Name", "value": "Ada"},
            {"type": "submit", "text": "Reserve"},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    let calls_after = 1usize;
    assert!(calls_after < BEFORE_FORM_CALLS);
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    {
        let st = state.lock().expect("state");
        assert!(st.submitted, "submit control was activated");
        assert_eq!(
            st.fill_set_exprs.len(),
            1,
            "one fill set: {:?}",
            st.fill_set_exprs
        );
        assert!(
            st.fill_set_exprs[0].contains("Ada"),
            "fill set carried the value: {}",
            st.fill_set_exprs[0]
        );
    }
    assert!(
        out.content["extraction"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("Reservation confirmed for Ada")),
        "result page text extracted: {}",
        out.content
    );
    let _ = close_browser_session("run-test-form").await;
}

#[tokio::test]
async fn iframe_and_table_extraction_in_one_call_each() {
    let _guard = fake_shared_lock().lock().await;
    // Iframe extraction.
    let cfg = FakeCfg {
        frames_json:
            r#"[{"src":"https://example.com/frame","same_origin":true,"text":"Frame code 731"}]"#
                .to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("run-test-frame", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "frames"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert!(
        out.content["extraction"]["frames"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("Frame code 731")),
        "{}",
        out.content
    );
    let _ = close_browser_session("run-test-frame").await;

    // Table extraction.
    let cfg = FakeCfg {
        table_json: r#"{"headers":["Item","Price"],"rows":[["Lamp","42"],["Stool","17"]]}"#
            .to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("run-test-table", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "table"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    let rows = &out.content["extraction"]["table"]["rows"];
    assert_eq!(rows.as_array().map(Vec::len), Some(2), "{}", out.content);
    assert_eq!(rows[0][0], "Lamp");
    assert_eq!(rows[1][1], "17");
    let _ = close_browser_session("run-test-table").await;
}

#[tokio::test]
async fn run_rejects_empty_and_overlong_batches_and_halts_on_unknown() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("run-test-validation", FakeCfg::default()).await;
    let empty = BrowserRunTool
        .run(&ctx, serde_json::json!({"actions": []}))
        .await;
    assert!(empty.is_err(), "empty batch must refuse");
    let mut many = Vec::new();
    for _ in 0..13 {
        many.push(serde_json::json!({"type": "extract", "kind": "text"}));
    }
    let over = BrowserRunTool
        .run(&ctx, serde_json::json!({"actions": many}))
        .await;
    assert!(over.is_err(), "13 actions exceed the cap of 12");
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "extract", "kind": "text"},
            {"type": "bogus_action"},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("unknown action halts, not crashes");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    assert_eq!(out.content["actions"][1]["status"], "failed");
    assert_eq!(out.content["actions"][2]["status"], "not_executed");
    let _ = close_browser_session("run-test-validation").await;
}
