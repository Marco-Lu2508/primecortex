//! Context compaction: shrink history while keeping the newest turns intact.

use primecortex_types::Message;

/// Compact `history` to roughly `target_messages`, keeping the first
/// (system) and newest messages verbatim and collapsing the middle into a
/// single summary message. Returns the (possibly unchanged) history.
#[must_use]
pub fn compact(history: Vec<Message>, target_messages: usize) -> Vec<Message> {
    if history.len() <= target_messages || target_messages < 3 {
        return history;
    }
    let keep_head = 1usize;
    let keep_tail = target_messages.saturating_sub(2).max(1);
    let split = history.len().saturating_sub(keep_tail);
    let (head, tail) = history.split_at(split.min(history.len()));
    let head = &head[..head.len().min(keep_head.max(1))];
    let middle = &history[head.len()..split];
    let mut summary = String::from("[context compacted]\n");
    for m in middle {
        let text = m.plain_text();
        if !text.is_empty() {
            summary.push_str(&text);
            summary.push('\n');
        }
    }
    let mut out: Vec<Message> = head.to_vec();
    out.push(Message::system(summary.trim_end().to_owned()));
    out.extend(tail.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_history_is_kept() {
        let h = vec![Message::user("a"), Message::user("b")];
        assert_eq!(compact(h.clone(), 10).len(), 2);
    }

    #[test]
    fn long_history_shrinks_to_target() {
        let h: Vec<Message> = (0..20)
            .map(|i| Message::user(format!("turn {i}")))
            .collect();
        let out = compact(h, 6);
        assert!(out.len() <= 6, "got {}", out.len());
        assert!(out.iter().any(|m| m.plain_text().contains("compacted")));
    }
}
