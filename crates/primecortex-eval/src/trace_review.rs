//! The `review` trace fact (W6 T45 §5): one fresh-context
//! critic pass attached to its turn's [`crate::trace::TurnTraceRecord`].
//! Kept beside `trace.rs` so that file stays thin; the recorder
//! hook itself lives in `trace.rs` next to the other facts.

use primecortex_core::agent::ReviewFacts;
use serde::{Deserialize, Serialize};

/// One critic finding in a trace record (mirrors
/// `primecortex_core::ReviewIssue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewIssueFact {
    /// Changed file the problem sits in.
    #[serde(default)]
    pub file: String,
    /// What is wrong.
    #[serde(default)]
    pub problem: String,
    /// Diff hunk or command evidence.
    #[serde(default)]
    pub evidence: String,
}

/// One independent-review pass in a trace record: verdict,
/// issues, provider-reported tokens, truncation and skip cause.
/// `#[serde(default)]` on every field: pre-T45 trace files parse
/// with an empty `reviews` list, never a fabricated verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewTraceFact {
    /// `ok` or `issues` (malformed replies count as `ok`).
    #[serde(default)]
    pub verdict: String,
    /// Findings (≤ 3; empty unless `verdict == "issues"`).
    #[serde(default)]
    pub issues: Vec<ReviewIssueFact>,
    /// Provider-reported critic tokens (prompt + completion).
    #[serde(default)]
    pub tokens: u64,
    /// Prompt-token half of `tokens` (bench rows sum the split).
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Completion-token half of `tokens`.
    #[serde(default)]
    pub completion_tokens: u64,
    /// Whether the diff section was truncated to the budget.
    #[serde(default)]
    pub truncated: bool,
    /// Skip cause (`provider_error`/`cancelled`); `""` clean.
    #[serde(default)]
    pub skipped_reason: String,
}

impl ReviewTraceFact {
    /// Map the core observer facts onto the trace shape.
    #[must_use]
    pub fn from_facts(facts: &ReviewFacts) -> Self {
        Self {
            verdict: facts.verdict.clone(),
            issues: facts
                .issues
                .iter()
                .map(|i| ReviewIssueFact {
                    file: i.file.clone(),
                    problem: i.problem.clone(),
                    evidence: i.evidence.clone(),
                })
                .collect(),
            tokens: facts.tokens,
            prompt_tokens: facts.prompt_tokens,
            completion_tokens: facts.completion_tokens,
            truncated: facts.truncated,
            skipped_reason: facts.skipped_reason.clone(),
        }
    }

    /// Total critic tokens in this fact (the field above, named
    /// for sum helpers that fold review spend into bench totals).
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::agent::{ModelStepFacts, TurnObserver};
    use primecortex_core::{ReviewFacts, ReviewIssue};

    #[test]
    fn recorder_attaches_review_to_last_step_record() {
        let recorder = crate::trace::TraceRecorder::new("sess", 0, "fake-model");
        recorder.on_model_step_finished(&ModelStepFacts {
            step: 1,
            input_tokens: Some(10),
            output_tokens: Some(2),
            cache_read_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            finish_reason: "stop".to_owned(),
            latency_ms: 3,
            config_hash: String::new(),
            served_provider: String::new(),
            served_model: String::new(),
        });
        recorder.on_review_finished(&ReviewFacts {
            verdict: "issues".to_owned(),
            issues: vec![ReviewIssue {
                file: "src.rs".to_owned(),
                problem: "wrong constant".to_owned(),
                evidence: "+let v = 2;".to_owned(),
            }],
            tokens: 42,
            prompt_tokens: 40,
            completion_tokens: 2,
            truncated: false,
            skipped_reason: String::new(),
        });
        let records = recorder.finish();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].reviews.len(), 1);
        assert_eq!(records[0].reviews[0].verdict, "issues");
        assert_eq!(records[0].reviews[0].issues[0].problem, "wrong constant");
        assert_eq!(records[0].reviews[0].total_tokens(), 42);
        let line = records[0].to_jsonl_line();
        assert!(
            line.contains("\"reviews\""),
            "jsonl carries reviews: {line}"
        );
        let parsed = crate::trace::TurnTraceRecord::from_jsonl_line(&line).expect("parse");
        assert_eq!(parsed.reviews, records[0].reviews);
    }

    #[test]
    fn review_fact_roundtrips_and_old_lines_parse() {
        let fact = ReviewTraceFact {
            verdict: "issues".to_owned(),
            issues: vec![ReviewIssueFact {
                file: "src.rs".to_owned(),
                problem: "wrong constant".to_owned(),
                evidence: "+let v = 2;".to_owned(),
            }],
            tokens: 42,
            prompt_tokens: 40,
            completion_tokens: 2,
            truncated: true,
            skipped_reason: String::new(),
        };
        let json = serde_json::to_string(&fact).expect("serialize fact");
        let parsed: ReviewTraceFact = serde_json::from_str(&json).expect("parse fact");
        assert_eq!(parsed, fact);
        assert_eq!(parsed.total_tokens(), 42);
        let old: ReviewTraceFact = serde_json::from_str("{}").expect("empty object parses");
        assert_eq!(old.verdict, "");
        assert!(old.issues.is_empty());
        assert_eq!(old.tokens, 0);
    }
}
