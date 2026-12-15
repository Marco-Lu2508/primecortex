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

/// Print the final `done` line for the `--autonomous` path
/// (which has no single [`TurnOutcome`]): token fields stay
/// `null` there because the outcome carries no per-field usage
/// split to report honestly.
pub(crate) fn print_json_done_autonomous(completed: bool, gate_failed: bool, session_id: &str) {
    print_json_line(&serde_json::json!({
        "type": "done",
        "finish_reason": if gate_failed {
            "gate_failed"
        } else if completed {
            "completed"
        } else {
            "incomplete"
        },
        "session_id": session_id,
        "usage": {
            "input_tokens": serde_json::Value::Null,
            "output_tokens": serde_json::Value::Null,
            "cached_input_tokens": serde_json::Value::Null,
            "cache_creation_tokens": serde_json::Value::Null,
        },
    }));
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
        }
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
