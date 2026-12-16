//! T53 in-session feedback prefix (generic, caller-owned): a
//! continued-session user message may OPEN with
//!
//! `Feedback (passed=false steps=9): <feedback text>`
//!
//! (also `passed=true`, steps optional). The CLI documents the
//! block; `run --feedback "..."` prepends it. Parsing is strict
//! (anchored prefix, closed parenthesis) so ordinary prompts
//! never match. No benchmark-specific strings live here.

/// Parse a leading feedback block. Returns
/// `(passed, steps, feedback_text)` when the message starts
/// with `Feedback (...)` (case-sensitive `Feedback`, the
/// documented spelling); `None` otherwise.
#[must_use]
pub fn parse_feedback_prefix(text: &str) -> Option<(bool, Option<i64>, String)> {
    let rest = text.strip_prefix("Feedback (")?;
    let (header, body) = rest.split_once("):")?;
    let mut passed: Option<bool> = None;
    let mut steps: Option<i64> = None;
    for part in header.split_whitespace() {
        if let Some(v) = part.strip_prefix("passed=") {
            passed = match v {
                "true" => Some(true),
                "false" => Some(false),
                _ => return None,
            };
        } else if part.starts_with("steps=") {
            let v = part.strip_prefix("steps=")?;
            steps = Some(v.parse::<i64>().ok()?);
        } else {
            return None;
        }
    }
    let passed = passed?;
    let feedback = body.trim().to_owned();
    if feedback.is_empty() {
        return None;
    }
    Some((passed, steps, feedback))
}

/// In-session verdict for one turn (T53 item 4): when the LAST
/// user message of `history` opens with a feedback block, build
/// the [`SessionVerdict`] for it (`needs_reflection` set when
/// the feedback asks for it via the failed state only — the
/// block has no extra flag channel, so passed blocks rely on
/// the failed/passed rule plus the `--needs-reflection` CLI
/// flag on `learning verdict`).
#[must_use]
pub fn in_session_verdict(
    history: &[primecortex_types::Message],
) -> Option<super::verdict::SessionVerdict> {
    let last_user = history
        .iter()
        .rev()
        .find(|m| m.role == primecortex_types::Role::User)?;
    let (passed, steps, feedback) = parse_feedback_prefix(&last_user.plain_text())?;
    Some(super::verdict::SessionVerdict {
        outcome: Some(passed),
        steps,
        feedback: Some(feedback),
        needs_reflection: !passed,
    })
}
