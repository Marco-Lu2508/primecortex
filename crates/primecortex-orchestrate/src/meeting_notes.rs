//! Meeting transcript parser & action-item extractor (#23).
//!
//! Converts diarized Zoom / Teams / Meet / Nextcloud Talk transcripts into
//! speaker statistics and structured `open_loops`-ready action items.

use crate::open_loops::{AutonomyTier, OpenLoop, OpenLoopStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Extracted action item from a meeting transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingActionItem {
    pub speaker: String,
    pub text: String,
    pub timestamp: String,
}

/// Analyzed meeting summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingSummary {
    pub meeting_id: String,
    pub speaker_turns: BTreeMap<String, usize>,
    pub action_items: Vec<MeetingActionItem>,
}

const ACTION_PREFIXES: &[&str] = &["action:", "todo:", "follow-up:", "followup:", "task:"];

/// Parse lines shaped like `[00:12] Alice: ACTION: Send updated quote`.
#[must_use]
pub fn extract_meeting_summary(meeting_id: &str, transcript: &str) -> MeetingSummary {
    let mut speaker_turns: BTreeMap<String, usize> = BTreeMap::new();
    let mut action_items = Vec::new();

    for raw in transcript.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (ts, rest) = if let Some(after_l) = line.strip_prefix('[')
            && let Some((t, r)) = after_l.split_once(']')
        {
            (t.trim().to_owned(), r.trim())
        } else {
            (String::new(), line)
        };
        let Some((speaker_raw, utterance_raw)) = rest.split_once(':') else {
            continue;
        };
        let speaker = speaker_raw.trim();
        let utterance = utterance_raw.trim();
        if speaker.is_empty() || utterance.is_empty() {
            continue;
        }
        *speaker_turns.entry(speaker.to_owned()).or_default() += 1;
        let lower = utterance.to_ascii_lowercase();
        for prefix in ACTION_PREFIXES {
            if let Some(byte_pos) = lower.find(prefix) {
                // Ensure word boundary before prefix (avoid `transaction:` matching `action:`),
                // without string slicing (`clippy::string-slice`).
                let prefix_chars = prefix.chars().count();
                let before_char_idx = lower
                    .char_indices()
                    .take_while(|(i, _)| *i < byte_pos)
                    .count();
                let before = if before_char_idx > 0 {
                    lower.chars().nth(before_char_idx - 1)
                } else {
                    None
                };
                if before.is_some_and(char::is_alphanumeric) {
                    continue;
                }
                let tail: String = utterance
                    .chars()
                    .skip(before_char_idx + prefix_chars)
                    .collect();
                let clean = tail.trim().to_owned();
                if !clean.is_empty() {
                    action_items.push(MeetingActionItem {
                        speaker: speaker.to_owned(),
                        text: clean,
                        timestamp: ts.clone(),
                    });
                }
                break;
            }
        }
    }

    MeetingSummary {
        meeting_id: meeting_id.to_owned(),
        speaker_turns,
        action_items,
    }
}

/// Convert extracted meeting action items into [`OpenLoop`] entries.
#[must_use]
pub fn meeting_items_to_loops(summary: &MeetingSummary, now_unix: i64) -> Vec<OpenLoop> {
    summary
        .action_items
        .iter()
        .enumerate()
        .map(|(i, item)| OpenLoop {
            id: format!("mtg-{}-{}", summary.meeting_id, i + 1),
            title: item.text.clone(),
            status: OpenLoopStatus::Open,
            autonomy_tier: AutonomyTier::Proactive,
            source_kind: "meeting".into(),
            source_ref: summary.meeting_id.clone(),
            waiting_on: Some(item.speaker.clone()),
            deadline_at: None,
            next_check_at: Some(now_unix + 3600),
            last_event_at: now_unix,
            summary: format!("{} ({})", item.text, item.timestamp),
            tags: vec!["meeting".into()],
            events: Vec::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_diarized_speaker_counts_and_action_items_as_open_loops() {
        let raw = "[00:10] Alice: Welcome everyone.\n[01:05] Bob: ACTION: Send revised contract\n[02:00] Alice: TODO: Schedule QA review\n";
        let summary = extract_meeting_summary("q4", raw);
        assert_eq!(summary.speaker_turns.get("Alice"), Some(&2));
        assert_eq!(summary.speaker_turns.get("Bob"), Some(&1));
        assert_eq!(summary.action_items.len(), 2);
        let loops = meeting_items_to_loops(&summary, 1000);
        assert_eq!(loops.len(), 2);
        assert_eq!(loops[0].id, "mtg-q4-1");
        assert_eq!(loops[0].waiting_on.as_deref(), Some("Bob"));
    }
}
