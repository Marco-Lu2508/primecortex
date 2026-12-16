//! Agent tests: review auto-skip and off paths (W6 T45).

use super::super::*;
use super::common::*;
use super::review::*;

#[tokio::test]
async fn review_auto_skips_no_change_verified_and_answer_only() {
    // (a) No workspace change: pure answer turn.
    let ws = temp_dir("review-skip-a");
    let provider = Arc::new(ReviewProvider::new(vec![Reply::Text("plain answer")]));
    let (out, _) = run_scripted(
        provider.clone(),
        AgentConfig::default(),
        &ws,
        "what is 2+2?",
    )
    .await;
    assert_eq!(provider.calls(), 1, "no critic cost for a pure answer");
    assert_eq!(out.review.skipped_reason, "no_change");

    // (b) Verification passed after the last edit.
    let ws2 = temp_dir("review-skip-b");
    std::fs::write(ws2.join("src.rs"), "let v = 1;\n").expect("seed");
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Call("tests.run", serde_json::json!({})),
        Reply::Text("edited and checks pass"),
    ]));
    let (out, _) = run_scripted(
        provider.clone(),
        AgentConfig::default(),
        &ws2,
        "bump the constant",
    )
    .await;
    assert_eq!(provider.calls(), 3, "verified turn skips the critic");
    assert_eq!(out.review.skipped_reason, "verified");

    // (c) Answer-only: one newly created output file, nothing else.
    let ws3 = temp_dir("review-skip-c");
    let provider = Arc::new(ReviewProvider::new(vec![
        Reply::Call(
            "fs.write",
            serde_json::json!({"path": "answer.txt", "content": "42\n"}),
        ),
        Reply::Text("wrote the answer file"),
    ]));
    let (out, _) = run_scripted(
        provider.clone(),
        AgentConfig::default(),
        &ws3,
        "write the answer to answer.txt",
    )
    .await;
    assert_eq!(provider.calls(), 2, "answer-only turn skips the critic");
    assert_eq!(out.review.skipped_reason, "answer_only");
    for dir in [&ws, &ws2, &ws3] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn review_off_never_calls_and_malformed_counts_as_ok() {
    let ws = temp_dir("review-off");
    std::fs::write(ws.join("src.rs"), "let v = 1;\n").expect("seed");
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Text("edited"),
    ]));
    let cfg = AgentConfig {
        review: ReviewMode::Off,
        ..AgentConfig::default()
    };
    let (out, _) = run_scripted(provider.clone(), cfg, &ws, "bump the constant").await;
    assert_eq!(provider.calls(), 2, "off: no critic call");
    assert_eq!(out.review.verdict, "off");
    assert_eq!(out.review.skipped_reason, "off");

    // Malformed critic reply -> ok, no revision round.
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Text("edited"),
        Reply::Text("sure thing, looks great to me!"),
    ]));
    let cfg = AgentConfig {
        review: ReviewMode::On,
        ..AgentConfig::default()
    };
    let (out, _) = run_scripted(provider.clone(), cfg, &ws, "bump the constant").await;
    assert_eq!(
        provider.calls(),
        3,
        "malformed reply accepts without revision"
    );
    assert_eq!(out.review.verdict, "ok");
    let _ = std::fs::remove_dir_all(&ws);
}
