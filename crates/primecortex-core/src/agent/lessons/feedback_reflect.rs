//! T53 verdict-triggered feedback reflection: ONE reviewer call
//! on the transcript tail + external feedback, producing at
//! most 3 typed items (lesson / environment fact / correction)
//! written through the T44 junk/generalisation gates, T52
//! dedupe (via `upsert_lesson`) and the store's supersession
//! mechanism. Idempotent per session (the verdict row is the
//! marker). Token accounting + a trace line cover the call.

use primecortex_types::ContentPart;

/// System prompt of the single reviewer call (T53+T54).
pub const FEEDBACK_REFLECTION_SYSTEM: &str = "You distil durable knowledge from external feedback on a finished session. \
First emit exactly one line `OUTCOME: passed` or `OUTCOME: failed` or `OUTCOME: unclear`, judging the feedback (and transcript) yourself. \
Then emit at most 3 lines, each starting with exactly one tag: LESSON:, FACT: or CORRECTION:. \
LESSON: one reusable procedure as situation/action/why (\"When ..: .. (..)\"), only when the verdict is failed or unclear. \
FACT: a durable statement about this workspace or environment (schema, directory layout, test/build commands, naming, units, conventions, traps) that transfers to OTHER future requests in the same environment — also on passed verdicts when the feedback or transcript reveals one. Never restate a single request's answer value or transient reading. Good pattern: prices in the prc column are stored in cents. Bad pattern: the answer to one request is 42. \
CORRECTION: \"X is wrong, Y is right\" for a claim the feedback refutes, stated as a reusable rule (which column/source/format to use), never as one request's result value. \
State concrete names, columns, files or values. Never vague advice, never JSON, never tool output echoes. \
If the feedback is only a neutral acknowledgment without pass/fail or corrective detail, emit ONLY `OUTCOME: unclear` and no FACT/CORRECTION/LESSON lines. \
If nothing durable follows, output only the OUTCOME line.";

/// User template of the reviewer call (T53; `{tail}`/`{feedback}`).
pub const FEEDBACK_REFLECTION_USER: &str = "External verdict: {outcome}\nExternal feedback:\n{feedback}\n\nSession transcript tail:\n{tail}";

/// One parsed reviewer item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackItem {
    /// Typed kind.
    pub kind: FeedbackItemKind,
    /// Item text (tag stripped, capped).
    pub text: String,
}

/// Typed kinds a feedback reflection may emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackItemKind {
    /// Reusable procedure (situation/action/why).
    Lesson,
    /// Durable workspace/environment statement.
    Fact,
    /// \"X is wrong, Y is right\" correction.
    Correction,
}

/// Outcome of [`apply_feedback_reflection`].
#[derive(Debug, Clone, PartialEq)]
pub struct FeedbackReflectionReport {
    /// True when the reviewer call ran.
    pub ran: bool,
    /// Items actually stored (lessons + facts + corrections).
    pub items_written: usize,
    /// Stored lesson id, when a lesson item landed.
    pub lesson_id: Option<String>,
    /// Stored fact entry ids (facts + corrections).
    pub fact_ids: Vec<String>,
    /// Reviewer tokens (`(input, output)`), best effort.
    pub tokens: (u64, u64),
    /// Reviewer-judged outcome (T54; reporting only).
    pub judged: JudgedOutcome,
}

/// Reviewer-judged outcome (T54 `OUTCOME:` line): reporting
/// only — never feeds utility counters (unverified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JudgedOutcome {
    /// Reviewer judged the session passed.
    Passed,
    /// Reviewer judged the session failed.
    Failed,
    /// Reviewer could not judge (`unclear`) or line absent.
    Unclear,
}

impl JudgedOutcome {
    /// Tri-state verdict value (`None` for unclear/absent).
    #[must_use]
    pub const fn as_option(self) -> Option<bool> {
        match self {
            Self::Passed => Some(true),
            Self::Failed => Some(false),
            Self::Unclear => None,
        }
    }
}

/// Parse the optional leading `OUTCOME:` line (T54). Returns
/// `(judgment, items)`; the OUTCOME line never counts as an item.
#[must_use]
pub fn parse_feedback_reply(reply: &str) -> (JudgedOutcome, Vec<FeedbackItem>) {
    let mut judged = JudgedOutcome::Unclear;
    for line in reply.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("OUTCOME:") {
            let word = rest.split_whitespace().next().unwrap_or_default();
            judged = match word.to_ascii_lowercase().as_str() {
                "passed" => JudgedOutcome::Passed,
                "failed" => JudgedOutcome::Failed,
                _ => JudgedOutcome::Unclear,
            };
            break;
        }
        if !trimmed.is_empty() {
            break;
        }
    }
    (judged, parse_feedback_items(reply))
}

/// Parse the reviewer's tagged reply into ≤3 typed items.
/// Untagged/junk lines are dropped; over-quota lines truncate.
#[must_use]
pub fn parse_feedback_items(reply: &str) -> Vec<FeedbackItem> {
    let mut out: Vec<FeedbackItem> = Vec::new();
    for line in reply.lines() {
        if out.len() >= 3 {
            break;
        }
        let trimmed = line.trim();
        let (kind, body) = if let Some(b) = trimmed.strip_prefix("LESSON:") {
            (FeedbackItemKind::Lesson, b)
        } else if let Some(b) = trimmed.strip_prefix("FACT:") {
            (FeedbackItemKind::Fact, b)
        } else if let Some(b) = trimmed.strip_prefix("CORRECTION:") {
            (FeedbackItemKind::Correction, b)
        } else {
            continue;
        };
        let text: String = body.trim().chars().take(600).collect();
        if is_junk_item(&text) {
            continue;
        }
        out.push(FeedbackItem {
            kind,
            text: text.trim().to_owned(),
        });
    }
    out
}

/// Shared junk refusal for one item: empty, raw JSON/tool echoes
/// and boilerplate (the T44 validator's cheap pre-checks; the
/// full validator still runs on writes).
fn is_junk_item(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.len() < 12 {
        return true;
    }
    if t.starts_with('{') || t.starts_with('[') || t.contains("\u{2192} ok:") {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    [
        "read carefully",
        "verify before finishing",
        "be careful",
        "be thorough",
        "check your work",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// Transcript context for the reviewer prompt: keeps the first
/// 3 discovery messages plus the last 6 messages on longer sessions
/// (each part capped char-safely).
pub(crate) fn transcript_tail(messages: &[primecortex_types::Message]) -> String {
    fn push_message(out: &mut String, message: &primecortex_types::Message) {
        for part in &message.content {
            match part {
                ContentPart::Text { text } => {
                    let capped: String = text.chars().take(420).collect();
                    if !capped.trim().is_empty() {
                        out.push_str(&capped);
                        out.push('\n');
                    }
                }
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    let args: String = arguments.to_string().chars().take(240).collect();
                    out.push_str(&format!("[call] {name} {args}\n"));
                }
                ContentPart::ToolResult { content, .. } => {
                    let capped: String = content.to_string().chars().take(240).collect();
                    out.push_str(&format!("[result] {capped}\n"));
                }
                _ => {}
            }
        }
    }
    let mut out = String::new();
    if messages.len() > 9 {
        for message in &messages[..3] {
            push_message(&mut out, message);
        }
        out.push_str("[... earlier steps omitted ...]\n");
        let start = messages.len().saturating_sub(6);
        for message in &messages[start..] {
            push_message(&mut out, message);
        }
    } else {
        for message in messages {
            push_message(&mut out, message);
        }
    }
    out
}
