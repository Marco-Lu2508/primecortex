//! Critic request building and verdict parsing (W6 T45 \u00a73):
//! the fixed fresh-context input (task + diffs + commands) and
//! the robust JSON verdict reader.

use primecortex_types::{ContentPart, Message, Role};

use super::critic::{
    ChangedFile, ExecutedCommand, MAX_REVIEW_ISSUES, ReviewIssue, ReviewTrace, ReviewVerdict,
    truncate_to_token_budget,
};

/// Build the critic request messages: the original task, the
/// changed files with unified diffs (truncated to the token
/// budget), and the executed commands with exit codes and the
/// last [`REVIEW_COMMAND_TAIL_LINES`] output lines, and the other
/// steps that failed (a missing input file). Assistant
/// prose is never included — the request is built from the user
/// task text and tool facts only. Returns the messages and
/// whether the diff section was truncated.
#[must_use]
pub fn build_critic_request(
    task: &str,
    changed: &[ChangedFile],
    commands: &[ExecutedCommand],
    failed_steps: &[String],
    diff_token_budget: usize,
) -> (Vec<Message>, bool) {
    let mut diff_text = String::new();
    for file in changed {
        diff_text.push_str(&format!("--- file: {}\n", file.path));
        if file.created {
            diff_text.push_str("+++ new file\n");
        }
        diff_text.push_str(&file.diff);
        if !file.diff.ends_with('\n') {
            diff_text.push('\n');
        }
    }
    let (diff_text, truncated) = truncate_to_token_budget(&diff_text, diff_token_budget);
    let mut body = format!("Task:\n{task}\n\nChanged files:\n{diff_text}");
    if !commands.is_empty() {
        body.push_str("\nExecuted commands:\n");
        for cmd in commands {
            let code = cmd
                .exit_code
                .map_or_else(|| "?".to_owned(), |c| c.to_string());
            body.push_str(&format!("$ {} (exit {code})\n{}\n", cmd.command, cmd.tail));
        }
    }
    if !failed_steps.is_empty() {
        body.push_str("\nOther steps that failed:\n");
        for step in failed_steps {
            body.push_str(&format!("- {step}\n"));
        }
    }
    (
        vec![Message {
            role: Role::User,
            content: vec![ContentPart::Text { text: body }],
        }],
        truncated,
    )
}

/// Parse a critic reply robustly: a JSON object (optionally
/// fenced) with `verdict` `ok|issues` and at most
/// [`MAX_REVIEW_ISSUES`] well-formed issues. Anything else is
/// `Ok` — malformed counts as ok, logged by the caller.
#[must_use]
pub fn parse_critic_verdict(raw: &str) -> ReviewVerdict {
    let Some(json_text) = extract_json_object(raw) else {
        return ReviewVerdict::Ok;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&json_text) else {
        return ReviewVerdict::Ok;
    };
    let verdict = value.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
    if !verdict.eq_ignore_ascii_case("issues") {
        return ReviewVerdict::Ok;
    }
    let mut issues = Vec::new();
    if let Some(items) = value.get("issues").and_then(|v| v.as_array()) {
        for item in items {
            if issues.len() >= MAX_REVIEW_ISSUES {
                break;
            }
            let field = |key: &str| {
                item.get(key)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            let (file, problem, evidence) = (field("file"), field("problem"), field("evidence"));
            if problem.is_empty() && evidence.is_empty() {
                continue;
            }
            issues.push(ReviewIssue {
                file,
                problem,
                evidence,
            });
        }
    }
    if issues.is_empty() {
        ReviewVerdict::Ok
    } else {
        ReviewVerdict::Issues(issues)
    }
}

fn extract_json_object(raw: &str) -> Option<String> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    // SAFETY-UTF8: `start`/`end` are byte indices of ASCII `{`/`}` in
    // `raw` per `find`/`rfind`; inclusive end crosses the `}`.
    #[allow(clippy::string_slice)]
    Some(raw[start..=end].to_owned())
}

/// Whether `raw` contains a JSON object at all (the malformed-
/// reply log line keys on this; the verdict itself defaults to
/// `ok` either way).
#[must_use]
pub fn has_json_object(raw: &str) -> bool {
    extract_json_object(raw).is_some()
}

/// Render the revision note injected into the agent's context
/// after an `issues` verdict: system-style role, findings only.
#[must_use]
pub fn render_revision_note(issues: &[ReviewIssue]) -> String {
    let mut note = String::from(
        "[independent review] A fresh-context reviewer that saw only the task, \
         the file changes and the executed commands doubts the current state. It \
         does not know what you read or what the user told you before, so it can be \
         wrong. Check each point. Fix what is really wrong and re-verify. Where your \
         work is right, leave it as it is: never delete or undo a requested result \
         because of a doubt. Then finish with the answer for the user, without \
         mentioning this review:\n",
    );
    for issue in issues {
        if issue.file.is_empty() {
            note.push_str(&format!(
                "- {} (evidence: {})\n",
                issue.problem, issue.evidence
            ));
        } else {
            note.push_str(&format!(
                "- {}: {} (evidence: {})\n",
                issue.file, issue.problem, issue.evidence
            ));
        }
    }
    note.trim_end().to_owned()
}

/// The `review` trace event payload (§5): one JSON object with
/// verdict, issues, tokens, truncated and skipped_reason.
#[must_use]
pub fn trace_event(trace: &ReviewTrace) -> serde_json::Value {
    let mut event = trace.to_json();
    if let serde_json::Value::Object(map) = &mut event {
        map.insert("type".to_owned(), serde_json::json!("review"));
    }
    event
}
