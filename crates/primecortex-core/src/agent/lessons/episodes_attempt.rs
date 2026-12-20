//! T61 multi-turn + full-payload episode attempt summariser:
//! single-turn structured responses preserve up to
//! [`EPISODE_ATTEMPT_MAX_CHARS`] (2000) chars so cumulative state
//! maps stay intact; multi-turn sessions condense early discovery,
//! edits, verification commands and final submission into one
//! trajectory string instead of keeping only the terminal message.

use primecortex_types::{ContentPart, Message, Role};

/// Request char cap stored per episode.
pub const EPISODE_REQUEST_MAX_CHARS: usize = 600;

/// Attempt char cap stored per episode (fits full cumulative
/// structured maps or multi-turn step trajectories).
pub const EPISODE_ATTEMPT_MAX_CHARS: usize = 2_000;

/// Feedback char cap stored per episode.
pub const EPISODE_FEEDBACK_MAX_CHARS: usize = 1_200;

/// Summarise a user prompt into a bounded `request`: strips a leading
/// `===...===` banner block and any trailing fenced JSON-schema block
/// when oversized, then keeps `head + tail` inside
/// [`EPISODE_REQUEST_MAX_CHARS`] so distinctive instance data survives.
#[must_use]
pub fn summarize_request(text: &str) -> String {
    let mut body = text.trim();
    if body.starts_with("===")
        && let Some((_first, rest)) = body.split_once('\n')
        && let Some((before_close, after_close)) = rest.split_once("\n=====")
        && before_close.len() < 1_200
        && let Some((_banner, candidate)) = after_close.split_once('\n')
    {
        let c = candidate.trim();
        if !c.is_empty() {
            body = c;
        }
    }
    if body.chars().count() > EPISODE_REQUEST_MAX_CHARS
        && let Some((prefix, _)) = body.rsplit_once("```json")
        && prefix.len() > body.len() / 3
    {
        let prefix = prefix.trim_end();
        let trimmed = prefix
            .rsplit_once('\n')
            .filter(|(_, last)| {
                let l = last.to_ascii_lowercase();
                l.contains("json") && l.contains("schema")
            })
            .map_or(prefix, |(head, _)| head.trim_end());
        if trimmed.chars().count() >= 80 {
            body = trimmed;
        }
    }
    let total = body.chars().count();
    if total <= EPISODE_REQUEST_MAX_CHARS {
        return body.to_owned();
    }
    let head: String = body.chars().take(220).collect();
    let tail: String = body.chars().skip(total.saturating_sub(360)).collect();
    format!("{head}\n...\n{tail}")
}

/// Char-safe prefix cap.
#[must_use]
pub(crate) fn cap_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn assistant_step_text(message: &Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in &message.content {
        match part {
            ContentPart::Text { text } => {
                let t = text.trim();
                if !t.is_empty() {
                    parts.push(t.to_owned());
                }
            }
            ContentPart::ToolCall {
                name, arguments, ..
            } => {
                parts.push(format!("{name} {arguments}"));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Summarise a session's assistant steps into a bounded `attempt`.
#[must_use]
pub fn summarize_attempt(messages: &[Message]) -> String {
    let steps: Vec<String> = messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(assistant_step_text)
        .filter(|s| !s.is_empty())
        .collect();
    if steps.is_empty() {
        // Fallback for synthetic transcripts without Role::Assistant.
        for message in messages.iter().rev() {
            let txt = assistant_step_text(message);
            if !txt.is_empty() {
                return cap_chars(&txt, EPISODE_ATTEMPT_MAX_CHARS);
            }
        }
        return String::new();
    }
    if steps.len() == 1 {
        return cap_chars(&steps[0], EPISODE_ATTEMPT_MAX_CHARS);
    }

    let n = steps.len();
    let mut selected: Vec<(usize, &str)> = Vec::new();
    let mut omitted = 0usize;
    if n <= 8 {
        for (i, s) in steps.iter().enumerate() {
            selected.push((i + 1, s.as_str()));
        }
    } else {
        for (i, s) in steps.iter().enumerate().take(3) {
            selected.push((i + 1, s.as_str()));
        }
        omitted = n - 8;
        for (i, s) in steps.iter().enumerate().skip(n - 5) {
            selected.push((i + 1, s.as_str()));
        }
    }

    let count = selected.len().max(1);
    let per_step = (EPISODE_ATTEMPT_MAX_CHARS.saturating_sub(64)) / count;
    let mut lines: Vec<String> = Vec::with_capacity(count + 1);
    for (idx, (step_no, raw)) in selected.iter().enumerate() {
        if omitted > 0 && idx == 3 {
            lines.push(format!("... ({omitted} earlier steps omitted) ..."));
        }
        let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let cap = if idx + 1 == count {
            per_step.max(320)
        } else {
            per_step.max(180)
        };
        lines.push(format!("[{step_no}] {}", cap_chars(&compact, cap)));
    }
    cap_chars(&lines.join(" | "), EPISODE_ATTEMPT_MAX_CHARS)
}
