//! Bench row-note runaway telemetry (W5 T33): pure formatting of
//! the per-turn guard counters, extracted from `runner.rs`.

/// Runaway-output telemetry fragment: per-turn guard counters
/// from the turn outcome, present on every row that ran a turn.
/// Lets the orchestrator characterize runaway steps (cap hits,
/// length finishes, degenerate aborts, recoveries).
pub(super) fn runaway_note(runaway: &primecortex_core::RunawayTelemetry) -> String {
    format!(
        "max_step_output_tokens={}; finish_length={}; degenerate_aborts={}; \
         truncation_recoveries={}",
        runaway.max_step_output_tokens,
        runaway.finish_length,
        runaway.degenerate_aborts,
        runaway.truncation_recoveries
    )
}

/// [`runaway_note`] fallback for rows with no outcome (turn error
/// or timeout kill): max/finish counts derive from the trace
/// records; abort/recovery counters are not observable without
/// the outcome and stay 0 (never fabricated).
pub(super) fn runaway_note_from_records(records: &[crate::trace::TurnTraceRecord]) -> String {
    let max_step = records
        .iter()
        .filter_map(|r| r.output_tokens)
        .max()
        .unwrap_or(0);
    let finish_length = records
        .iter()
        .filter(|r| matches!(r.finish_reason.as_str(), "length" | "max_tokens"))
        .count();
    format!(
        "max_step_output_tokens={max_step}; finish_length={finish_length}; \
         degenerate_aborts=0; truncation_recoveries=0"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::TurnTraceRecord;

    fn record(output: Option<u64>, finish_reason: &str) -> TurnTraceRecord {
        TurnTraceRecord {
            session_id: "s".into(),
            turn_index: 0,
            step: 0,
            model: "m".into(),
            input_tokens: Some(10),
            cached_input_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            output_tokens: output,
            model_latency_ms: None,
            tools: Vec::new(),
            finish_reason: finish_reason.into(),
            config_hash: String::new(),
            served_provider: String::new(),
            served_model: String::new(),
            reviews: Vec::new(),
        }
    }

    #[test]
    fn runaway_note_renders_outcome_counters_and_record_fallback() {
        // W5 T33: outcome counters render verbatim into the row note.
        let telemetry = primecortex_core::RunawayTelemetry {
            max_step_output_tokens: 16384,
            finish_length: 2,
            degenerate_aborts: 1,
            truncation_recoveries: 1,
            output_truncated: false,
            degenerate_output: false,
        };
        assert_eq!(
            runaway_note(&telemetry),
            "max_step_output_tokens=16384; finish_length=2; degenerate_aborts=1; \
             truncation_recoveries=1"
        );
        // No-outcome fallback derives max/finish from records only.
        assert_eq!(
            runaway_note_from_records(&[record(Some(900), "stop"), record(Some(4200), "length")]),
            "max_step_output_tokens=4200; finish_length=1; degenerate_aborts=0; \
             truncation_recoveries=0"
        );
    }
}
