//! Per-turn trace schema (Opus masterplan Phase 1.2).
//!
//! One [`TurnTraceRecord`] per model step of a turn: provider-reported
//! token counts, harness-measured model latency, and one
//! [`ToolTraceFact`] per tool dispatch of that step. Records serialize
//! as JSONL (one JSON object per line) for append-only trace files.
//!
//! Honesty rules baked into the schema:
//! - `input_tokens` / `output_tokens` are `Option`: `None` when the
//!   provider reported none on that step's `Done` event. They are
//!   never estimated from text lengths.
//! - `cached_input_tokens` is `Option` and is `None` whenever the
//!   provider does not report cached-token counts. As of 2026-12-11
//!   the Anthropic wire reports them (surfaced on
//!   [`ModelStepFacts::cache_read_tokens`]); every other wire emits
//!   no cache event, so those records carry honest `None`.
//! - `model_latency_ms` is harness wall time (dispatch → stream end),
//!   `Option` only for records constructed by hand without a
//!   measurement; recorder-built records always carry `Some`.
//! - `finish_reason` is the canonical provider finish reason, or `""`
//!   when the stream ended without a `Done` event (never upgraded).
//!
//! The emission seam lives in `primecortex-core`: the agent loop calls
//! the additive default-no-op observer callbacks
//! `on_model_step_finished` / `on_tool_call_timed`. This crate's
//! [`TraceRecorder`] implements them and assembles records; core never
//! depends on this schema.

use primecortex_core::agent::{ModelStepFacts, ToolCallFacts, TurnObserver};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// One tool dispatch inside a traced step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTraceFact {
    /// Tool name (e.g. `fs.write`).
    pub name: String,
    /// Harness-measured dispatch latency in milliseconds.
    pub latency_ms: u64,
    /// Whether the result fed to the model was an error.
    pub is_error: bool,
    /// Byte length of the JSON-serialized result content.
    pub bytes_returned: u64,
}

/// Trace of one model step within one turn (Phase 1.2 schema).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTraceRecord {
    /// Session the turn belongs to.
    pub session_id: String,
    /// 0-based turn index within the session (the suite runner runs
    /// one turn per session, so it is 0 there).
    pub turn_index: u64,
    /// 0-based model-step index within the turn.
    pub step: u64,
    /// Provider's default model label for this run.
    pub model: String,
    /// Prompt tokens reported by the provider for this step;
    /// `None` when reported none (never estimated).
    pub input_tokens: Option<u64>,
    /// Cached-input tokens when the provider reports them; `None`
    /// otherwise (all wires except Anthropic today, see module docs).
    pub cached_input_tokens: Option<u64>,
    /// Completion tokens reported by the provider for this step;
    /// `None` when reported none (never estimated).
    pub output_tokens: Option<u64>,
    /// Harness-measured model wall time for this step, dispatch to
    /// stream end; `None` only on hand-built records.
    pub model_latency_ms: Option<u64>,
    /// Tool dispatches after this step's model call, in order.
    pub tools: Vec<ToolTraceFact>,
    /// Canonical finish reason (`""` when no `Done` arrived).
    pub finish_reason: String,
    /// Canonical config hash of the turn (Opus Runde 3): SHA-256
    /// over toolset names, lesson-store mode + turn-start store
    /// snapshot hash, budgets, stall thresholds, keepalive/verify
    /// bits and the frozen costly-p50 override — computed by the
    /// core loop (`primecortex_core::agent::compute_config_hash`)
    /// and carried on the step facts. Identical on every record of
    /// one turn. `#[serde(default)]`: pre-existing trace files
    /// without the field parse as `""` (unknown config), never
    /// upgraded to a fabricated hash.
    #[serde(default)]
    pub config_hash: String,
}

impl TurnTraceRecord {
    /// Serialize as one JSONL line (no trailing newline).
    ///
    /// # Panics
    /// Never in practice (struct of scalars/strings/`Vec`); a panic
    /// here would mean serde itself failed on plain data.
    #[must_use]
    pub fn to_jsonl_line(&self) -> String {
        serde_json::to_string(self).expect("trace record is plain serializable data")
    }

    /// Parse one JSONL line back into a record.
    ///
    /// # Errors
    /// Returns the serde error message when the line is not a valid
    /// `TurnTraceRecord` JSON object.
    pub fn from_jsonl_line(line: &str) -> Result<Self, String> {
        serde_json::from_str(line).map_err(|e| e.to_string())
    }
}

/// Serialize records as JSONL text (one object per line, trailing
/// newline after the last record; empty input → empty string).
#[must_use]
pub fn records_to_jsonl(records: &[TurnTraceRecord]) -> String {
    let mut out = String::new();
    for record in records {
        out.push_str(&record.to_jsonl_line());
        out.push('\n');
    }
    out
}

/// Parse JSONL text back into records. Blank lines are skipped.
///
/// # Errors
/// Returns `line <n>: <serde error>` for the first malformed line
/// (1-based line number, blank lines counted).
pub fn parse_jsonl(text: &str) -> Result<Vec<TurnTraceRecord>, String> {
    let mut records = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record =
            TurnTraceRecord::from_jsonl_line(line).map_err(|e| format!("line {}: {e}", idx + 1))?;
        records.push(record);
    }
    Ok(records)
}

/// A step whose tool dispatches are still arriving (internal state).
#[derive(Debug)]
struct PendingStep {
    step: usize,
    input_tokens: Option<u32>,
    cache_read_tokens: Option<u32>,
    output_tokens: Option<u32>,
    finish_reason: String,
    latency_ms: u64,
    config_hash: String,
    tools: Vec<ToolTraceFact>,
}

#[derive(Debug, Default)]
struct RecorderState {
    pending: Option<PendingStep>,
    finished: Vec<TurnTraceRecord>,
}

/// [`TurnObserver`] adapter that assembles [`TurnTraceRecord`]s from
/// the core loop's additive step/tool facts callbacks.
///
/// Callback order in the agent loop is synchronous and fixed: step
/// facts for step *k*, then timed facts for every tool dispatched
/// after that model call, then step facts for step *k+1*. The
/// recorder therefore buffers the latest step as pending, attaches
/// tool facts to it, and flushes it when the next step arrives (or
/// on [`TraceRecorder::finish`]).
///
/// `cached_input_tokens` maps the step facts' `cache_read_tokens`:
/// `Some` only when the provider reported cache reads for that step
/// (Anthropic today), honest `None` otherwise.
#[derive(Debug)]
pub struct TraceRecorder {
    session_id: String,
    turn_index: u64,
    model: String,
    /// Fallback config hash for facts that carry none (hand-built
    /// observers / pre-field core): stamped onto records whose
    /// step facts have an empty `config_hash`. Live core facts
    /// always carry the turn hash and win. `""` = unknown config.
    config_hash: String,
    state: Mutex<RecorderState>,
}

impl TraceRecorder {
    /// Recorder for one turn of one session on one model.
    #[must_use]
    pub fn new(session_id: impl Into<String>, turn_index: u64, model: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            turn_index,
            model: model.into(),
            config_hash: String::new(),
            state: Mutex::new(RecorderState::default()),
        }
    }

    /// Stamp a fallback config hash (see the field docs): used only
    /// when a step's facts carry an empty `config_hash`. Hosts that
    /// compute the hash outside the core loop (suite-style rigs)
    /// set it here; the core loop's own facts already carry it.
    #[must_use]
    pub fn with_config_hash(mut self, config_hash: impl Into<String>) -> Self {
        self.config_hash = config_hash.into();
        self
    }

    /// The fallback config hash this recorder was built with
    /// (`""` when none was set).
    #[must_use]
    pub fn config_hash(&self) -> &str {
        &self.config_hash
    }

    fn flush_locked(&self, state: &mut RecorderState) {
        if let Some(pending) = state.pending.take() {
            state.finished.push(TurnTraceRecord {
                session_id: self.session_id.clone(),
                turn_index: self.turn_index,
                step: u64::try_from(pending.step).unwrap_or(u64::MAX),
                model: self.model.clone(),
                input_tokens: pending.input_tokens.map(u64::from),
                // Cache reads ride the step facts (Anthropic today);
                // absent report stays honest None, never derived.
                cached_input_tokens: pending.cache_read_tokens.map(u64::from),
                output_tokens: pending.output_tokens.map(u64::from),
                model_latency_ms: Some(pending.latency_ms),
                tools: pending.tools,
                finish_reason: pending.finish_reason,
                // Facts-carried turn hash wins; the recorder's
                // configured fallback only fills hand-built facts.
                config_hash: if pending.config_hash.is_empty() {
                    self.config_hash.clone()
                } else {
                    pending.config_hash
                },
            });
        }
    }

    /// All records so far, flushing the pending step. Idempotent:
    /// a second call returns the same records (the pending step was
    /// already moved into the finished list).
    #[must_use]
    pub fn finish(&self) -> Vec<TurnTraceRecord> {
        let mut state = self.state.lock().expect("trace recorder lock");
        self.flush_locked(&mut state);
        state.finished.clone()
    }
}

impl TurnObserver for TraceRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}

    fn on_model_step_finished(&self, facts: &ModelStepFacts) {
        let mut state = self.state.lock().expect("trace recorder lock");
        self.flush_locked(&mut state);
        state.pending = Some(PendingStep {
            step: facts.step,
            input_tokens: facts.input_tokens,
            cache_read_tokens: facts.cache_read_tokens,
            output_tokens: facts.output_tokens,
            finish_reason: facts.finish_reason.clone(),
            latency_ms: facts.latency_ms,
            config_hash: facts.config_hash.clone(),
            tools: Vec::new(),
        });
    }

    fn on_tool_call_timed(&self, facts: &ToolCallFacts) {
        let mut state = self.state.lock().expect("trace recorder lock");
        if let Some(pending) = state.pending.as_mut() {
            pending.tools.push(ToolTraceFact {
                name: facts.name.clone(),
                latency_ms: facts.latency_ms,
                is_error: facts.is_error,
                bytes_returned: u64::try_from(facts.bytes_returned).unwrap_or(u64::MAX),
            });
        }
        // No pending step: a tool dispatch outside a model step
        // cannot be attributed to a record and is dropped. The core
        // loop only dispatches tools after a step, so this is a
        // defensive no-op, not an expected path.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> TurnTraceRecord {
        TurnTraceRecord {
            session_id: "suite-write-file-content-seed7".to_owned(),
            turn_index: 0,
            step: 1,
            model: "fake-model".to_owned(),
            input_tokens: Some(42),
            cached_input_tokens: None,
            output_tokens: Some(9),
            model_latency_ms: Some(3),
            tools: vec![ToolTraceFact {
                name: "fs.write".to_owned(),
                latency_ms: 1,
                is_error: false,
                bytes_returned: 57,
            }],
            finish_reason: "tool_calls".to_owned(),
            config_hash: "cfg-hash-sample".to_owned(),
        }
    }

    #[test]
    fn jsonl_roundtrip_preserves_record_exactly() {
        let record = sample_record();
        let line = record.to_jsonl_line();
        assert!(!line.contains('\n'), "one line: {line}");
        let parsed = TurnTraceRecord::from_jsonl_line(&line).expect("parse own line");
        assert_eq!(parsed, record);
        // Option honesty survives the wire: absent cache counts stay
        // explicit null, not 0.
        let value: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(value["cached_input_tokens"], serde_json::Value::Null);
        assert_eq!(value["input_tokens"], 42);
    }

    #[test]
    fn jsonl_block_roundtrip_and_blank_lines() {
        let records = vec![
            sample_record(),
            TurnTraceRecord {
                step: 2,
                finish_reason: "stop".to_owned(),
                tools: Vec::new(),
                ..sample_record()
            },
        ];
        let text = records_to_jsonl(&records);
        let with_blanks = format!("\n{text}\n\n");
        let parsed = parse_jsonl(&with_blanks).expect("parse block");
        assert_eq!(parsed, records);
        assert_eq!(records_to_jsonl(&[]), "");
        assert_eq!(parse_jsonl("").expect("empty"), Vec::new());
    }

    #[test]
    fn jsonl_parser_reports_malformed_line_number() {
        let good = sample_record().to_jsonl_line();
        let text = format!("{good}\nnot json\n");
        let err = parse_jsonl(&text).expect_err("malformed line must error");
        assert!(err.starts_with("line 2:"), "{err}");
    }

    #[test]
    fn recorder_groups_tools_under_their_step() {
        let recorder = TraceRecorder::new("sess-1", 0, "fake-model");
        recorder.on_model_step_finished(&ModelStepFacts {
            step: 0,
            input_tokens: Some(10),
            output_tokens: Some(4),
            cache_read_tokens: Some(7),
            finish_reason: "tool_calls".to_owned(),
            latency_ms: 2,
            config_hash: "turn-cfg-hash".to_owned(),
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "fs.read".to_owned(),
            is_error: false,
            latency_ms: 1,
            bytes_returned: 12,
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "fs.write".to_owned(),
            is_error: true,
            latency_ms: 5,
            bytes_returned: 30,
        });
        recorder.on_model_step_finished(&ModelStepFacts {
            step: 1,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            finish_reason: "stop".to_owned(),
            latency_ms: 1,
            config_hash: "turn-cfg-hash".to_owned(),
        });
        let records = recorder.finish();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].session_id, "sess-1");
        assert_eq!(records[0].model, "fake-model");
        assert_eq!(records[0].input_tokens, Some(10));
        assert_eq!(records[0].output_tokens, Some(4));
        // Reported cache read maps through; unreported stays None.
        assert_eq!(records[0].cached_input_tokens, Some(7));
        assert_eq!(records[0].model_latency_ms, Some(2));
        assert_eq!(records[0].tools.len(), 2);
        assert_eq!(records[0].tools[1].name, "fs.write");
        assert!(records[0].tools[1].is_error);
        assert_eq!(records[0].tools[1].bytes_returned, 30);
        // Second step: unreported tokens stay None, no tools carried over.
        assert_eq!(records[1].input_tokens, None);
        assert_eq!(records[1].cached_input_tokens, None);
        assert!(records[1].tools.is_empty());
        assert_eq!(records[1].finish_reason, "stop");
        // The facts-carried turn config hash rides every record.
        assert_eq!(records[0].config_hash, "turn-cfg-hash");
        assert_eq!(records[1].config_hash, "turn-cfg-hash");
        // finish() is idempotent.
        assert_eq!(recorder.finish(), records);
    }

    #[test]
    fn config_hash_missing_in_old_jsonl_parses_as_unknown() {
        // Pre-field trace lines (no config_hash key) stay readable:
        // empty string = unknown config, never a fabricated hash.
        let mut value: serde_json::Value =
            serde_json::from_str(&sample_record().to_jsonl_line()).expect("json");
        value.as_object_mut().expect("object").remove("config_hash");
        let line = serde_json::to_string(&value).expect("reserialize");
        let parsed = TurnTraceRecord::from_jsonl_line(&line).expect("old line parses");
        assert_eq!(parsed.config_hash, "");
        assert_eq!(parsed.session_id, "suite-write-file-content-seed7");
    }

    #[test]
    fn recorder_fallback_config_hash_only_fills_empty_facts() {
        let facts = |hash: &str| ModelStepFacts {
            step: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            finish_reason: "stop".to_owned(),
            latency_ms: 1,
            config_hash: hash.to_owned(),
        };
        // Empty facts hash -> recorder fallback.
        let rec = TraceRecorder::new("s", 0, "m").with_config_hash("fallback-hash");
        assert_eq!(rec.config_hash(), "fallback-hash");
        rec.on_model_step_finished(&facts(""));
        assert_eq!(rec.finish()[0].config_hash, "fallback-hash");
        // Facts hash wins over the fallback.
        let rec2 = TraceRecorder::new("s", 0, "m").with_config_hash("fallback-hash");
        rec2.on_model_step_finished(&facts("facts-hash"));
        assert_eq!(rec2.finish()[0].config_hash, "facts-hash");
        // No fallback configured -> honest empty.
        let rec3 = TraceRecorder::new("s", 0, "m");
        rec3.on_model_step_finished(&facts(""));
        assert_eq!(rec3.finish()[0].config_hash, "");
    }
}
