//! Agent tests: review trigger/request units (W6 T45).

use super::super::*;

use super::review::CRITIC_OK;
use crate::agent::critic::{
    ChangedFile, ExecutedCommand, ReviewDecision, ReviewVerdict, TurnChangeFacts,
    build_critic_request, parse_critic_verdict, review_decision,
};

#[test]
fn review_request_truncation_and_verdict_parsing() {
    let big = "x".repeat(4_000);
    let changed = vec![ChangedFile {
        path: "big.rs".to_owned(),
        diff: format!("+{big}"),
        created: false,
    }];
    let (messages, truncated) = build_critic_request("task", &changed, &[], &[], 10);
    assert!(truncated, "over-budget diff section is truncated");
    assert!(
        messages[0].plain_text().contains("[review diff truncated"),
        "truncation is recorded in the request"
    );
    let (messages, truncated) = build_critic_request("task", &changed, &[], &[], 100_000);
    assert!(!truncated);
    assert!(messages[0].plain_text().contains(&big));

    // Commands ride along with exit codes.
    let commands = vec![ExecutedCommand {
        command: "cargo test".to_owned(),
        exit_code: Some(101),
        tail: "FAILED. 0 passed".to_owned(),
    }];
    let (messages, _) = build_critic_request("task", &[], &commands, &[], 100);
    let body = messages[0].plain_text();
    assert!(body.contains("$ cargo test (exit 101)"), "{body}");
    assert!(body.contains("FAILED. 0 passed"), "{body}");

    // Parse: ok, fenced, issues capped at 3, junk -> ok.
    assert_eq!(parse_critic_verdict(CRITIC_OK), ReviewVerdict::Ok);
    assert_eq!(
        parse_critic_verdict("```json\n{\"verdict\":\"ok\",\"issues\":[]}\n```"),
        ReviewVerdict::Ok
    );
    let four = r#"{"verdict":"issues","issues":[
        {"file":"a","problem":"p1","evidence":"e1"},
        {"file":"b","problem":"p2","evidence":"e2"},
        {"file":"c","problem":"p3","evidence":"e3"},
        {"file":"d","problem":"p4","evidence":"e4"}]}"#;
    match parse_critic_verdict(four) {
        ReviewVerdict::Issues(issues) => assert_eq!(issues.len(), 3, "capped at 3 issues"),
        other => panic!("expected issues, got {other:?}"),
    }
    assert_eq!(
        parse_critic_verdict(r#"{"verdict":"issues","issues":[]}"#),
        ReviewVerdict::Ok,
        "issues verdict without issues counts as ok"
    );
    assert_eq!(parse_critic_verdict("no json here"), ReviewVerdict::Ok);
    assert_eq!(parse_critic_verdict(""), ReviewVerdict::Ok);
}

#[test]
fn review_decision_exact_rule_matrix() {
    use crate::reflect::VerificationEvidence;

    let edited = TurnChangeFacts {
        fs_changed: vec!["src.rs".to_owned()],
        fs_created: Vec::new(),
        commands: Vec::new(),
        failed_steps: Vec::new(),
        any_tool_error: false,
    };
    let created_only = TurnChangeFacts {
        fs_changed: vec!["out.txt".to_owned()],
        fs_created: vec!["out.txt".to_owned()],
        commands: Vec::new(),
        failed_steps: Vec::new(),
        any_tool_error: false,
    };
    let empty = TurnChangeFacts::default();
    let verified = Some(VerificationEvidence::TestsPassedAfterLastMutation);

    // off always skips; cancelled beats everything.
    assert_eq!(
        review_decision(ReviewMode::Off, &edited, None, true, false),
        ReviewDecision::Skip("off")
    );
    assert_eq!(
        review_decision(ReviewMode::On, &edited, None, true, true),
        ReviewDecision::Skip("cancelled")
    );
    // not clean / no change never run, even when on.
    assert_eq!(
        review_decision(ReviewMode::On, &edited, None, false, false),
        ReviewDecision::Skip("not_clean")
    );
    assert_eq!(
        review_decision(ReviewMode::On, &empty, None, true, false),
        ReviewDecision::Skip("no_change")
    );
    // on runs despite verification pass and answer-only shape.
    assert_eq!(
        review_decision(ReviewMode::On, &edited, verified, true, false),
        ReviewDecision::Run
    );
    assert_eq!(
        review_decision(ReviewMode::On, &created_only, None, true, false),
        ReviewDecision::Run
    );
    // auto: verified and answer-only skip; plain edit runs.
    assert_eq!(
        review_decision(ReviewMode::Auto, &edited, verified, true, false),
        ReviewDecision::Skip("verified")
    );
    assert_eq!(
        review_decision(ReviewMode::Auto, &created_only, None, true, false),
        ReviewDecision::Skip("answer_only")
    );
    assert_eq!(
        review_decision(ReviewMode::Auto, &edited, None, true, false),
        ReviewDecision::Run
    );
    // auto answer-only needs the single-created-file shape:
    // a shell command in the turn disqualifies it.
    let created_with_cmd = TurnChangeFacts {
        commands: vec![ExecutedCommand {
            command: "ls".to_owned(),
            exit_code: Some(0),
            tail: String::new(),
        }],
        ..created_only
    };
    assert_eq!(
        review_decision(ReviewMode::Auto, &created_with_cmd, None, true, false),
        ReviewDecision::Run
    );
}

/// A task named `input.csv`, only `input.tsv` existed, and the result was
/// right. The critic did not see the failed read, objected, and the agent
/// deleted the result because the note ordered it to fix every point.
#[test]
fn the_critic_sees_failed_steps_and_cannot_order_a_deletion() {
    use crate::agent::critic::{ReviewIssue, render_revision_note};
    let message = |role, part| Message {
        role,
        content: vec![part],
    };
    let history = [
        Message::user("Read data/input.csv and write summary.txt"),
        message(
            Role::Assistant,
            ContentPart::ToolCall {
                id: "1".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "data/input.csv" }),
            },
        ),
        message(
            Role::Tool,
            ContentPart::ToolResult {
                tool_call_id: "1".to_owned(),
                name: "fs.read".to_owned(),
                content: serde_json::json!("no such file"),
                is_error: true,
            },
        ),
    ];
    let facts = crate::agent::critic_facts::turn_change_facts(&history);
    let (messages, _) = build_critic_request("task", &[], &[], &facts.failed_steps, 100);
    let body = messages[0].plain_text();
    assert!(
        body.contains("data/input.csv") && body.contains("no such file"),
        "{body}"
    );
    let note = render_revision_note(&[ReviewIssue {
        file: "summary.txt".to_owned(),
        problem: "wrong source".to_owned(),
        evidence: "input.tsv".to_owned(),
    }]);
    assert!(
        note.contains("never delete") && !note.contains("Fix each one"),
        "{note}"
    );
}
