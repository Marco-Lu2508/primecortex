//! Headless JSON mode for `run` (T17A-4): one JSON object per
//! line on stdout (`text` / `tool_call` / `tool_result` events
//! from a [`TurnObserver`], then a final `done` line). Text mode
//! is untouched — the observer is attached only in json mode.

use primecortex_core::{TurnObserver, TurnOutcome};
use std::io::Write as _;

/// Output mode for `run` (`--mode text|json`, default `text`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunMode {
    /// Human-readable text output (historical behaviour).
    Text,
    /// JSONL events on stdout for headless consumers.
    Json,
}

/// Resolve `--mode` (unset = `text`). Unknown values are an
/// `Err` naming the flag; `cmd_run` turns that into exit 2.
pub(crate) fn resolve_run_mode(raw: Option<&str>) -> Result<RunMode, String> {
    match raw {
        None | Some("text") => Ok(RunMode::Text),
        Some("json") => Ok(RunMode::Json),
        Some(other) => Err(format!("unknown --mode {other:?} (expected text|json)")),
    }
}

/// Print one JSON value as a single stdout line. Write errors
/// (broken pipe) end the line quietly — observers must never
/// panic the turn over a closed consumer.
fn print_json_line(value: &serde_json::Value) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

/// [`TurnObserver`] printing JSONL events to stdout. Text deltas
/// are emitted as they arrive (one `text` object per delta, like
/// the SSE surface); each callback takes the stdout lock for its
/// whole line, so lines can never tear. The final `done` line is
/// printed by [`print_json_done`] after the turn returns.
pub(crate) struct JsonRunObserver;

impl JsonRunObserver {
    /// New observer (stateless).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self
    }
}

impl TurnObserver for JsonRunObserver {
    fn on_text_delta(&self, delta: &str) {
        print_json_line(&serde_json::json!({"type": "text", "text": delta}));
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        print_json_line(&serde_json::json!({
            "type": "tool_call",
            "name": tool,
            "arguments": arguments,
        }));
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        print_json_line(&serde_json::json!({
            "type": "tool_result",
            "name": tool,
            "is_error": is_error,
        }));
    }

    fn on_review_finished(&self, facts: &primecortex_core::ReviewFacts) {
        print_json_line(&serde_json::json!({
            "type": "review",
            "verdict": facts.verdict,
            "issues": facts.issues.iter().map(|i| serde_json::json!({
                "file": i.file, "problem": i.problem, "evidence": i.evidence,
            })).collect::<Vec<_>>(),
            "tokens": facts.tokens,
            "truncated": facts.truncated,
            "skipped_reason": facts.skipped_reason,
        }));
    }
}

/// The final `done` object for one finished turn. Usage fields
/// are `None`-honest like `TurnTraceRecord`: token counts are
/// `null` when the provider reported none (never estimated, and
/// never a fabricated 0); cache counts are `null` until a wire
/// reports cache usage.
pub(crate) fn json_done_value(out: &TurnOutcome, session_id: &str) -> serde_json::Value {
    let reported = out.usage.turns_reported > 0;
    let cached = out.usage.cache_turns_reported > 0;
    serde_json::json!({
        "type": "done",
        "finish_reason": out.stop_reason(),
        "session_id": session_id,
        "steps": out.steps,
        // W5 T33 runaway telemetry: same counters as the bench row
        // note, so headless consumers see cap/recovery/guard activity.
        "max_step_output_tokens": out.runaway.max_step_output_tokens,
        "finish_length": out.runaway.finish_length,
        "degenerate_aborts": out.runaway.degenerate_aborts,
        "truncation_recoveries": out.runaway.truncation_recoveries,
        // W6 T45: the fresh-context review outcome (verdict, issues,
        // critic tokens, truncation, skip reason) for this turn.
        "review": out.review.to_json(),
        "usage": {
            "input_tokens": reported.then_some(out.usage.prompt_tokens),
            "output_tokens": reported.then_some(out.usage.completion_tokens),
            "cached_input_tokens":
                cached.then_some(out.usage.cache_read_input_tokens),
            "cache_creation_tokens":
                cached.then_some(out.usage.cache_creation_input_tokens),
        },
    })
}

/// Print the final `done` line for one finished turn.
pub(crate) fn print_json_done(out: &TurnOutcome, session_id: &str) {
    print_json_line(&json_done_value(out, session_id));
}

/// The terminal `error` object for a failed turn in JSON mode
/// (CLI-5): a headless consumer must be able to distinguish a
/// mid-turn failure from a truncated stream.
#[must_use]
pub(crate) fn json_error_value(message: &str, session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "error",
        "error": message,
        "finish_reason": "error",
        "session_id": session_id,
    })
}

/// Print the terminal `error` line for a failed turn (JSON mode).
pub(crate) fn print_json_error(message: &str, session_id: &str) {
    print_json_line(&json_error_value(message, session_id));
}

/// The final `done` object for the `--autonomous` path
/// (which has no single [`TurnOutcome`]): carries the steps actually
/// run and the reported total tokens (CLI-33); the input/output
/// split stays `null` because the outcome carries no per-field
/// usage split to report honestly.
#[must_use]
pub(crate) fn json_done_autonomous_value(
    completed: bool,
    gate_failed: bool,
    session_id: &str,
    steps: usize,
    total_tokens: u64,
) -> serde_json::Value {
    serde_json::json!({
        "type": "done",
        "finish_reason": if gate_failed {
            "gate_failed"
        } else if completed {
            "completed"
        } else {
            "incomplete"
        },
        "session_id": session_id,
        "steps": steps,
        "usage": {
            "input_tokens": serde_json::Value::Null,
            "output_tokens": serde_json::Value::Null,
            "total_tokens": total_tokens,
            "cached_input_tokens": serde_json::Value::Null,
            "cache_creation_tokens": serde_json::Value::Null,
        },
    })
}

/// Print the final `done` line for the `--autonomous` path.
pub(crate) fn print_json_done_autonomous(
    completed: bool,
    gate_failed: bool,
    session_id: &str,
    steps: usize,
    total_tokens: u64,
) {
    print_json_line(&json_done_autonomous_value(
        completed,
        gate_failed,
        session_id,
        steps,
        total_tokens,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::Usage;

    fn outcome(usage: Usage) -> TurnOutcome {
        TurnOutcome {
            text: "ready".to_owned(),
            tools_run: Vec::new(),
            steps: 1,
            finished_cleanly: true,
            usage,
            cancelled: false,
            self_refine_rounds: 0,
            quiet_stop: false,
            loop_guard_stopped: false,
            stall_aborted: false,
            stall_would_nudge: false,
            stall_would_abort: false,
            budget_exhausted: false,
            persist_error: false,
            runaway: primecortex_core::RunawayTelemetry::default(),
            ..Default::default()
        }
    }

    #[test]
    fn json_error_value_is_a_terminal_error_line() {
        // CLI-5: a failed turn in JSON mode ends with this line, not
        // a silently truncated event stream.
        let err = json_error_value("provider down", "sess-9");
        assert_eq!(err["type"], "error");
        assert_eq!(err["error"], "provider down");
        assert_eq!(err["finish_reason"], "error");
        assert_eq!(err["session_id"], "sess-9");
    }

    #[test]
    fn autonomous_done_carries_steps_and_total_tokens() {
        // CLI-33: the autonomous variant matches the normal `done`
        // shape (`steps` present) and reports the real total.
        let done = json_done_autonomous_value(true, false, "sess-2", 3, 1234);
        assert_eq!(done["type"], "done");
        assert_eq!(done["finish_reason"], "completed");
        assert_eq!(done["steps"], 3);
        assert_eq!(done["usage"]["total_tokens"], 1234);
        assert_eq!(done["usage"]["input_tokens"], serde_json::Value::Null);
        let failed = json_done_autonomous_value(false, true, "sess-2", 1, 0);
        assert_eq!(failed["finish_reason"], "gate_failed");
        assert_eq!(failed["steps"], 1);
    }

    #[test]
    fn resolve_run_mode_defaults_text_and_rejects_unknown() {
        assert_eq!(resolve_run_mode(None), Ok(RunMode::Text));
        assert_eq!(resolve_run_mode(Some("text")), Ok(RunMode::Text));
        assert_eq!(resolve_run_mode(Some("json")), Ok(RunMode::Json));
        let err = resolve_run_mode(Some("yaml")).expect_err("unknown mode");
        assert!(err.contains("--mode"), "{err}");
        assert!(err.contains("yaml"), "{err}");
    }

    #[test]
    fn json_done_usage_is_null_when_provider_reported_none() {
        let done = json_done_value(&outcome(Usage::default()), "sess-1");
        assert_eq!(done["type"], "done");
        assert_eq!(done["finish_reason"], "end_turn");
        assert_eq!(done["usage"]["input_tokens"], serde_json::Value::Null);
        assert_eq!(done["usage"]["output_tokens"], serde_json::Value::Null);
        assert_eq!(
            done["usage"]["cached_input_tokens"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn json_done_carries_runaway_counters() {
        // W5 T33: done line exposes the guard counters verbatim.
        let mut out = outcome(Usage::default());
        out.runaway.max_step_output_tokens = 16384;
        out.runaway.finish_length = 2;
        out.runaway.degenerate_aborts = 1;
        out.runaway.truncation_recoveries = 1;
        out.runaway.output_truncated = true;
        let done = json_done_value(&out, "sess-7");
        assert_eq!(done["finish_reason"], "output_truncated");
        assert_eq!(done["max_step_output_tokens"], 16384);
        assert_eq!(done["finish_length"], 2);
        assert_eq!(done["degenerate_aborts"], 1);
        assert_eq!(done["truncation_recoveries"], 1);
    }

    #[test]
    fn json_done_usage_carries_reported_counts() {
        let mut usage = Usage::default();
        usage.add(Some(11), Some(7));
        usage.add_cache(Some(3), Some(2));
        let done = json_done_value(&outcome(usage), "sess-1");
        assert_eq!(done["usage"]["input_tokens"], 11);
        assert_eq!(done["usage"]["output_tokens"], 7);
        assert_eq!(done["usage"]["cached_input_tokens"], 3);
        assert_eq!(done["usage"]["cache_creation_tokens"], 2);
    }
}
