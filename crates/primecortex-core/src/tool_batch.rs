//! Per-call planning for a batch of tool calls.
//!
//! Every call is validated on its own, so one malformed call never discards its
//! valid siblings. A response truncated at the token limit rejects the whole
//! batch, because even arguments that parse may be incomplete.

use std::collections::HashSet;

const LENGTH_CUTOFF_REASON: &str = "response cut off at max_tokens";
const MUTATING_REASON: &str = "mutating tool serialized";

/// Longest id, name or reason shown in a trace line, in characters.
const MAX_TRACE_FIELD_CHARS: usize = 160;

/// One tool call as received from the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchItemInput {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments. An empty string is not valid JSON; callers that allow
    /// calls without arguments should normalize it to `{}` first.
    pub raw_arguments: String,
    pub mutates: bool,
}

/// What to do with one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchDecision {
    DispatchParallel,
    DispatchSerial { reason: String },
    RejectMalformed { reason: String },
}

/// Decision for one tool call, in input order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTraceEntry {
    pub id: String,
    pub name: String,
    pub decision: BatchDecision,
}

impl BatchTraceEntry {
    fn new(item: &BatchItemInput, decision: BatchDecision) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone(),
            decision,
        }
    }
}

/// Plans a batch, returning exactly one entry per item in input order.
pub fn plan_tool_batch(items: &[BatchItemInput], length_cutoff: bool) -> Vec<BatchTraceEntry> {
    if length_cutoff {
        return items
            .iter()
            .map(|item| {
                BatchTraceEntry::new(
                    item,
                    BatchDecision::RejectMalformed {
                        reason: LENGTH_CUTOFF_REASON.to_string(),
                    },
                )
            })
            .collect();
    }

    let errors: Vec<Option<String>> = items
        .iter()
        .map(|item| argument_error(&item.raw_arguments))
        .collect();

    // Rejected calls never run, so they do not force siblings to be serialized.
    let mutating_names: HashSet<&str> = items
        .iter()
        .zip(&errors)
        .filter(|(item, error)| item.mutates && error.is_none())
        .map(|(item, _)| item.name.as_str())
        .collect();

    items
        .iter()
        .zip(errors)
        .map(|(item, error)| {
            let decision = match error {
                Some(reason) => BatchDecision::RejectMalformed { reason },
                None if item.mutates => BatchDecision::DispatchSerial {
                    reason: MUTATING_REASON.to_string(),
                },
                None if mutating_names.contains(item.name.as_str()) => {
                    BatchDecision::DispatchSerial {
                        reason: format!(
                            "read-only call serialized: another `{}` call in this batch mutates",
                            item.name
                        ),
                    }
                }
                None => BatchDecision::DispatchParallel,
            };
            BatchTraceEntry::new(item, decision)
        })
        .collect()
}

fn argument_error(raw_arguments: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw_arguments)
        .err()
        .map(|err| format!("invalid JSON arguments: {err}"))
}

/// Formats a trace with one line per entry and at most `max_lines` lines.
///
/// If entries have to be hidden, the last line states how many.
pub fn format_batch_trace(entries: &[BatchTraceEntry], max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }

    let shown = if entries.len() <= max_lines {
        entries.len()
    } else {
        max_lines - 1
    };
    let hidden = entries.len() - shown;

    let mut lines: Vec<String> = entries.iter().take(shown).map(format_entry).collect();
    if hidden > 0 {
        lines.push(format!("... (+{hidden} more)"));
    }
    lines.join("\n")
}

fn format_entry(entry: &BatchTraceEntry) -> String {
    let id = one_line(&entry.id);
    let name = one_line(&entry.name);
    match &entry.decision {
        BatchDecision::DispatchParallel => format!("[{id}] {name}: parallel"),
        BatchDecision::DispatchSerial { reason } => {
            format!("[{id}] {name}: serial ({})", one_line(reason))
        }
        BatchDecision::RejectMalformed { reason } => {
            format!("[{id}] {name}: rejected ({})", one_line(reason))
        }
    }
}

/// Replaces control characters and caps the length on a character boundary.
fn one_line(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(MAX_TRACE_FIELD_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.chars().nth(MAX_TRACE_FIELD_CHARS).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, name: &str, raw_arguments: &str, mutates: bool) -> BatchItemInput {
        BatchItemInput {
            id: id.to_string(),
            name: name.to_string(),
            raw_arguments: raw_arguments.to_string(),
            mutates,
        }
    }

    fn is_rejected(entry: &BatchTraceEntry) -> bool {
        matches!(entry.decision, BatchDecision::RejectMalformed { .. })
    }

    #[test]
    fn sibling_reads_survive_one_malformed_call() {
        let plan = plan_tool_batch(
            &[
                item("1", "read_file", r#"{"path":"a"}"#, false),
                item("2", "read_file", r#"{"path":"#, false),
                item("3", "search", r#"{"q":"x"}"#, false),
            ],
            false,
        );
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].decision, BatchDecision::DispatchParallel);
        assert!(is_rejected(&plan[1]));
        assert_eq!(plan[1].id, "2");
        assert_eq!(plan[2].decision, BatchDecision::DispatchParallel);
    }

    #[test]
    fn length_cutoff_rejects_everything() {
        let plan = plan_tool_batch(
            &[
                item("1", "read_file", "{}", false),
                item("2", "write_file", "{}", true),
            ],
            true,
        );
        assert_eq!(plan.len(), 2);
        for entry in &plan {
            assert_eq!(
                entry.decision,
                BatchDecision::RejectMalformed {
                    reason: "response cut off at max_tokens".to_string()
                }
            );
        }
    }

    #[test]
    fn mutating_calls_are_serialized_and_other_reads_stay_parallel() {
        let plan = plan_tool_batch(
            &[
                item("1", "write_file", "{}", true),
                item("2", "read_file", "{}", false),
            ],
            false,
        );
        assert_eq!(
            plan[0].decision,
            BatchDecision::DispatchSerial {
                reason: "mutating tool serialized".to_string()
            }
        );
        assert_eq!(plan[1].decision, BatchDecision::DispatchParallel);
    }

    #[test]
    fn read_sharing_name_with_mutating_call_is_serialized() {
        let plan = plan_tool_batch(
            &[
                item("1", "shell", r#"{"cmd":"ls"}"#, false),
                item("2", "shell", r#"{"cmd":"rm x"}"#, true),
            ],
            false,
        );
        match &plan[0].decision {
            BatchDecision::DispatchSerial { reason } => assert!(reason.contains("`shell`")),
            other => panic!("unexpected decision: {other:?}"),
        }
    }

    #[test]
    fn malformed_mutating_call_does_not_serialize_reads() {
        let plan = plan_tool_batch(
            &[
                item("1", "shell", "{}", false),
                item("2", "shell", "{oops", true),
            ],
            false,
        );
        assert_eq!(plan[0].decision, BatchDecision::DispatchParallel);
        assert!(is_rejected(&plan[1]));
    }

    #[test]
    fn empty_arguments_are_malformed() {
        let plan = plan_tool_batch(&[item("1", "list", "", false)], false);
        assert!(is_rejected(&plan[0]));
    }

    #[test]
    fn empty_batch_yields_empty_plan() {
        assert!(plan_tool_batch(&[], false).is_empty());
        assert!(plan_tool_batch(&[], true).is_empty());
    }

    #[test]
    fn trace_lists_every_entry_when_it_fits() {
        let plan = plan_tool_batch(
            &[
                item("1", "read_file", "{}", false),
                item("2", "write_file", "{}", true),
            ],
            false,
        );
        assert_eq!(
            format_batch_trace(&plan, 2),
            "[1] read_file: parallel\n[2] write_file: serial (mutating tool serialized)"
        );
    }

    #[test]
    fn trace_is_capped_including_summary_line() {
        let items: Vec<BatchItemInput> = (0..5)
            .map(|i| item(&i.to_string(), "read_file", "{}", false))
            .collect();
        let plan = plan_tool_batch(&items, false);

        let trace = format_batch_trace(&plan, 3);
        assert_eq!(trace.lines().count(), 3);
        assert!(trace.ends_with("... (+3 more)"));

        assert_eq!(format_batch_trace(&plan, 1), "... (+5 more)");
        assert_eq!(format_batch_trace(&plan, 0), "");
        assert_eq!(format_batch_trace(&[], 3), "");
    }

    #[test]
    fn trace_fields_stay_on_one_line_and_are_truncated() {
        let long_name = "é".repeat(MAX_TRACE_FIELD_CHARS + 10);
        let plan = plan_tool_batch(&[item("a\nb", &long_name, "{}", false)], false);
        let trace = format_batch_trace(&plan, 5);
        assert_eq!(trace.lines().count(), 1);
        assert!(trace.starts_with("[a b] "));
        assert!(trace.contains('…'));
    }
}
