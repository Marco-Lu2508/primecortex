//! Agent tests: fresh-context review flows (W6 T45).

use primecortex_tools::ToolContext;

use super::super::*;
use super::common::*;
use super::review::*;

#[tokio::test]
async fn review_ok_no_extra_round_and_tokens_counted() {
    let ws = temp_dir("review-ok");
    std::fs::write(ws.join("src.rs"), "let v = 1;\n").expect("seed");
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Text("edited"),
        Reply::Text(CRITIC_OK),
    ]));
    let cfg = AgentConfig {
        review: ReviewMode::On,
        ..AgentConfig::default()
    };
    let (out, history) = run_scripted(provider.clone(), cfg, &ws, "bump the constant").await;
    assert_eq!(provider.calls(), 3, "edit + answer + critic, no revision");
    assert_eq!(out.review.verdict, "ok");
    assert_eq!(out.review.tokens, 2, "critic call spend (1+1)");
    assert_eq!(out.usage.total(), 6, "critic tokens fold into turn usage");
    assert_eq!(out.steps, 2);
    assert!(out.finished_cleanly);
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("[independent review]"), "{joined}");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn review_issues_one_revision_round_then_accept() {
    let ws = temp_dir("review-issues");
    std::fs::write(ws.join("src.rs"), "let v = 1;\n").expect("seed");
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Text("first answer claims it is done"),
        Reply::Text(CRITIC_ISSUES),
        Reply::Text("revised answer"),
    ]));
    let recorder = Arc::new(ReviewRecorder::default());
    let cfg = AgentConfig {
        review: ReviewMode::On,
        ..AgentConfig::default()
    };
    let agent =
        Agent::new(provider.clone(), review_registry(), cfg).with_observer(recorder.clone());
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-review".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "set the constant to 3", &ctx)
        .await
        .expect("turn");
    assert_eq!(provider.calls(), 4, "edit + answer + critic + revision");
    assert_eq!(out.review.verdict, "issues");
    assert_eq!(out.review.issues.len(), 1);
    assert_eq!(out.steps, 3, "revision consumed one more agent round");
    assert!(out.text.contains("revised answer"), "text: {}", out.text);
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("[independent review]"), "{joined}");
    assert!(joined.contains("constant is still wrong"), "{joined}");
    let facts = recorder.facts.lock().expect("facts").clone();
    assert_eq!(facts.len(), 1, "one review trace event: {facts:?}");
    assert_eq!(facts[0].verdict, "issues");
    assert_eq!(facts[0].issues.len(), 1);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn review_critic_input_is_pure_no_assistant_prose() {
    let ws = temp_dir("review-purity");
    std::fs::write(ws.join("src.rs"), "let v = 1;\n").expect("seed");
    let provider = Arc::new(ReviewProvider::new(vec![
        edit_call(),
        Reply::Text("CONFIDENT-CLAIM the fix is certainly correct"),
        Reply::Text(CRITIC_OK),
    ]));
    let cfg = AgentConfig {
        review: ReviewMode::On,
        ..AgentConfig::default()
    };
    let _ = run_scripted(provider.clone(), cfg, &ws, "set the constant to 3").await;
    let systems = provider.systems.lock().expect("systems").clone();
    let bodies = provider.bodies.lock().expect("bodies").clone();
    let counts = provider.message_counts.lock().expect("counts").clone();
    assert_eq!(counts[2], 1, "critic call is ONE fresh-context message");
    assert!(
        systems[2].contains("independent reviewer"),
        "critic system prompt: {}",
        systems[2]
    );
    assert!(
        !systems[2].contains("PrimeCortex"),
        "critic must not see the solver system prompt: {}",
        systems[2]
    );
    let body = &bodies[2];
    assert!(
        body.contains("set the constant to 3"),
        "task present: {body}"
    );
    assert!(body.contains("src.rs"), "changed file present: {body}");
    assert!(body.contains("+let v = 2;"), "diff present: {body}");
    assert!(
        !body.contains("CONFIDENT-CLAIM"),
        "assistant prose must never reach the critic: {body}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}
