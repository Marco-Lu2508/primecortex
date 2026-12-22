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
//! - `cache_creation_tokens` (additive pc28) is the creation half of
//!   the same report, surfaced on
//!   [`ModelStepFacts::cache_creation_tokens`]; `None` likewise, so
//!   the cache-read share denominator
//!   (`prompt + cache_read + cache_creation`) is computable from
//!   trace records alone.
//! - `model_latency_ms` is harness wall time (dispatch → stream end),
//!   `Option` only for records constructed by hand without a
//!   measurement; recorder-built records always carry `Some`.
//! - A tool fact's `command` (pc28, additive) is the requested shell
//!   command for `shell.run` / `code.exec` dispatches and `""` for
//!   every other tool (and for pre-pc28 trace files): it is the
//!   fact that lets efficiency reporting classify cargo/verify
//!   dispatches from measured facts instead of guessing from the
//!   tool name alone.
//! - A tool fact's `target_path` (Wave 4, additive) is the fs-family
//!   `path` argument for `fs.read`/`fs.write`/`fs.edit`/`fs.mkdir`/
//!   `fs.ls` dispatches and `""` otherwise (and for pre-Wave-4 trace
//!   files): the acted-on fact that lets analyses pair an included
//!   lesson with the path the agent actually touched. Redacted
//!   core-side by the same rule as `command`.
//! - `finish_reason` is the canonical provider finish reason, or `""`
//!   when the stream ended without a `Done` event (never upgraded).
//!
//! The emission seam lives in `primecortex-core`: the agent loop calls
//! the additive default-no-op observer callbacks
//! `on_model_step_finished` / `on_tool_call_timed`. This crate's
//! [`TraceRecorder`] implements them and assembles records; core never
//! depends on this schema.
//! - `reviews` (additive, W6 T45): fresh-context critic passes of
//!   the turn (`ok`/`issues`, issues, tokens, truncated, skip
//!   reason) attached to the turn's last step record; empty on
//!   pre-T45 records.

use crate::trace_review::ReviewTraceFact;
use primecortex_core::agent::{ModelStepFacts, ReviewFacts, ToolCallFacts, TurnObserver};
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
    /// Requested shell command for `shell.run` / `code.exec`
    /// dispatches (additive pc28 field, carried from
    /// [`ToolCallFacts::command`]); `""` for every other tool.
    /// `#[serde(default)]`: pre-pc28 trace files without the field
    /// parse as `""` (unclassifiable), never as a guessed command.
    #[serde(default)]
    pub command: String,
    /// Target path for fs-family dispatches (Wave 4 acted-on
    /// instrumentation, additive; carried from
    /// [`ToolCallFacts::target_path`], already redacted core-side);
    /// `\"\"` for every other tool. `#[serde(default)]`: pre-Wave-4
    /// trace files without the field parse as `\"\"`.
    #[serde(default)]
    pub target_path: String,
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
    /// Cache-creation input tokens when the provider reports them
    /// (additive pc28, beside `cached_input_tokens`); `None`
    /// otherwise. `#[serde(default)]`: pre-pc28 trace files parse
    /// as `None` (unknown), never as a fabricated 0.
    #[serde(default)]
    pub cache_creation_tokens: Option<u64>,
    /// Reasoning tokens reported for this step (subset of
    /// `output_tokens`); `None` when the wire reported none.
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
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
    /// Serving provider slug (D7, from `ModelStepFacts`); `""` on pre-field records. Pricing uses this pair, not `model`.
    #[serde(default)]
    pub served_provider: String,
    /// Serving model id (D7); `""` likewise.
    #[serde(default)]
    pub served_model: String,
    /// Fresh-context review passes of this turn (W6 T45), in
    /// round order; `#[serde(default)]`: pre-T45 trace files
    /// parse as empty (no review ran / unknown), never upgraded.
    #[serde(default)]
    pub reviews: Vec<ReviewTraceFact>,
}

impl TurnTraceRecord {
    /// Serialize as one JSONL line (no trailing newline).
    ///
    /// Never panics: if serialization somehow failed on this plain
    /// data struct, the empty JSON object is emitted instead (a
    /// visibly broken record a reader can reject, not a crash).
    #[must_use]
    pub fn to_jsonl_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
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

/// Shell-like tool names whose dispatches carry a `command` fact
/// (mirrors the core loop's [`ToolCallFacts::command`] fill rule).
const SHELL_TOOL_NAMES: [&str; 2] = ["shell.run", "code.exec"];

/// Write-shaped tool names: a turn step counts as changing a file
/// when it dispatched one of these (turn-decomposition heuristic,
/// see [`trace_retry_rate`]). `code.exec` is deliberately absent:
/// a shell command may or may not write, and the trace facts carry
/// no write flag for it — guessing would fabricate the retry rate.
const FILE_WRITE_TOOL_NAMES: [&str; 3] = ["fs.write", "fs.edit", "fs.mkdir"];

/// Whether one tool fact is a shell dispatch that ran cargo (or a
/// `verify:`-marked verification command): the tool is shell-like
/// AND its recorded command's first token is `cargo` (path prefixes
/// such as `/usr/bin/cargo` count), or the command carries a leading
/// `verify:` marker ([`strip_verify_marker`] semantics of the shell
/// tool: `verify: cargo test …` counts whatever follows the marker).
///
/// Facts without a recorded command (non-shell tools, pre-pc28
/// records) never classify — `false`, never a guess from the name.
#[must_use]
pub fn is_cargo_tool_fact(fact: &ToolTraceFact) -> bool {
    if !SHELL_TOOL_NAMES.contains(&fact.name.as_str()) || fact.command.trim().is_empty() {
        return false;
    }
    let stripped = fact
        .command
        .trim()
        .strip_prefix("verify:")
        .map_or(fact.command.trim(), |rest| rest.trim_start());
    let first = stripped.split_whitespace().next().unwrap_or("");
    let binary = first.rsplit('/').next().unwrap_or(first);
    binary == "cargo"
}

/// Wall-time decomposition of one turn's trace records (pc28,
/// Opus R7 Q5): how much of the traced time was model streaming
/// (`model_latency_ms`, summed over steps that carry one), how much
/// tool dispatch (`ToolTraceFact::latency_ms`, summed over every
/// dispatch), and how much of the *tool* time ran cargo/verify
/// ([`is_cargo_tool_fact`]). The residual against the turn's
/// harness wall time (loop overhead the trace does not time) is
/// derived by callers that know the wall time — this struct only
/// reports measured components, never a residual share.
///
/// Honest `None`s: a component with no contributing fact at all is
/// `None`, not 0 — 0 ms of tool time means "no tool facts were
/// recorded", which is a different claim from "tools took 0 ms".
/// `cargo_share_of_tool_time` is `None` whenever the denominator is
/// absent or zero (the [`CARGO_SHARE_UNAVAILABLE_REASON`] case); note
/// it is also `None` for an arm whose shell facts predate the pc28
/// `command` field — those dispatches are unclassifiable, not
/// cargo-free, and the reason string says so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnDecomposition {
    /// Sum of `model_latency_ms` over steps carrying one; `None`
    /// when no step carried a measurement.
    pub model_latency_ms: Option<u64>,
    /// Sum of `latency_ms` over every recorded tool dispatch;
    /// `None` when no tool fact was recorded at all.
    pub tool_latency_ms: Option<u64>,
    /// Subset of `tool_latency_ms` spent in cargo/verify shell
    /// dispatches ([`is_cargo_tool_fact`]); `Some(0)` when shell
    /// dispatches carried commands (classifiable) but none ran
    /// cargo, `None` only when no shell dispatch carried a command
    /// fact at all (see the module reason constant) — never
    /// silently 0 for unclassifiable input.
    pub cargo_tool_latency_ms: Option<u64>,
    /// `cargo_tool_latency_ms / tool_latency_ms`; `None` when
    /// either side is absent or the denominator is 0.
    pub cargo_share_of_tool_time: Option<f64>,
    /// Number of recorded tool dispatches.
    pub tool_dispatches: u64,
    /// Number of cargo/verify shell dispatches.
    pub cargo_dispatches: u64,
}

/// Why `cargo_share…` is `None` for a record/arm without classifiable
/// shell facts (pc28). Surfaced verbatim in efficiency reports so a
/// reader never has to guess whether "no cargo share" means "no
/// cargo ran" (it does not).
pub const CARGO_SHARE_UNAVAILABLE_REASON: &str = "no shell.run/code.exec dispatch carried a \
command fact; cargo share is unclassifiable (pre-pc28 traces record no command), not zero";

/// Decompose one turn's trace records into model/tool/cargo time
/// (see [`TurnDecomposition`] for the exact rules). Pure: no I/O,
/// records in, numbers out.
#[must_use]
pub fn turn_decomposition(records: &[TurnTraceRecord]) -> TurnDecomposition {
    let mut model_latency_ms: Option<u64> = None;
    let mut tool_latency_ms: Option<u64> = None;
    let mut cargo_sum: u64 = 0;
    let mut saw_classifiable_shell = false;
    let mut tool_dispatches: u64 = 0;
    let mut cargo_dispatches: u64 = 0;
    for record in records {
        if let Some(latency) = record.model_latency_ms {
            model_latency_ms = Some(model_latency_ms.unwrap_or(0).saturating_add(latency));
        }
        for tool in &record.tools {
            tool_dispatches = tool_dispatches.saturating_add(1);
            tool_latency_ms = Some(tool_latency_ms.unwrap_or(0).saturating_add(tool.latency_ms));
            if SHELL_TOOL_NAMES.contains(&tool.name.as_str()) && !tool.command.trim().is_empty() {
                saw_classifiable_shell = true;
            }
            if is_cargo_tool_fact(tool) {
                cargo_dispatches = cargo_dispatches.saturating_add(1);
                cargo_sum = cargo_sum.saturating_add(tool.latency_ms);
            }
        }
    }
    // cargo ⊆ tool total by construction (summed from the same
    // facts); "classifiable shell, no cargo" is a measured Some(0),
    // while no classifiable shell fact at all stays honest None.
    let cargo_tool_latency_ms = saw_classifiable_shell.then_some(cargo_sum);
    let cargo_share_of_tool_time = match (cargo_tool_latency_ms, tool_latency_ms) {
        (Some(cargo), Some(total)) if total > 0 => Some(cargo as f64 / total as f64),
        _ => None,
    };
    TurnDecomposition {
        model_latency_ms,
        tool_latency_ms,
        cargo_tool_latency_ms,
        cargo_share_of_tool_time,
        tool_dispatches,
        cargo_dispatches,
    }
}

/// Whether one trace step changed a file, by its dispatch facts:
/// it dispatched a write-shaped tool ([`FILE_WRITE_TOOL_NAMES`]).
/// Shell dispatches never count (no write fact exists for them).
fn step_changed_file(record: &TurnTraceRecord) -> bool {
    record
        .tools
        .iter()
        .any(|t| FILE_WRITE_TOOL_NAMES.contains(&t.name.as_str()))
}

/// Retry rate of one turn's trace records (pc28): share of steps
/// after the first that dispatched no file-changing tool — steps
/// spent reading, searching, thinking or re-running commands
/// without moving a file. `None` with fewer than 2 steps (no retry
/// opportunity exists to measure) or when no step facts exist at
/// all. Steps are taken in record order. Heuristic, documented as
/// such: a step whose shell command writes via redirection is
/// misread as a retry — the trace facts carry no shell-write flag,
/// and inventing one would be worse than the disclosed heuristic.
#[must_use]
pub fn trace_retry_rate(records: &[TurnTraceRecord]) -> Option<f64> {
    if records.len() < 2 {
        return None;
    }
    let tail = &records[1..];
    let without_change = tail.iter().filter(|r| !step_changed_file(r)).count();
    Some(without_change as f64 / tail.len() as f64)
}

/// A step whose tool dispatches are still arriving (internal state).
#[derive(Debug)]
struct PendingStep {
    step: usize,
    input_tokens: Option<u32>,
    cache_read_tokens: Option<u32>,
    cache_creation_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
    output_tokens: Option<u32>,
    finish_reason: String,
    latency_ms: u64,
    config_hash: String,
    served_provider: String,
    served_model: String,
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
                cache_creation_tokens: pending.cache_creation_tokens.map(u64::from),
                reasoning_tokens: pending.reasoning_tokens.map(u64::from),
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
                served_provider: pending.served_provider,
                served_model: pending.served_model,
                reviews: Vec::new(),
            });
        }
    }

    /// All records so far, flushing the pending step. Idempotent:
    /// a second call returns the same records (the pending step was
    /// already moved into the finished list).
    #[must_use]
    pub fn finish(&self) -> Vec<TurnTraceRecord> {
        // Poison recovery: a thread that panicked while holding the
        // lock must not wedge every later trace call. The guarded
        // state stays structurally consistent (pending/finished are
        // only moved between fields), so recovering the inner value
        // is safe here.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.flush_locked(&mut state);
        state.finished.clone()
    }
}

impl TurnObserver for TraceRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}

    fn on_model_step_finished(&self, facts: &ModelStepFacts) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.flush_locked(&mut state);
        state.pending = Some(PendingStep {
            step: facts.step,
            input_tokens: facts.input_tokens,
            cache_read_tokens: facts.cache_read_tokens,
            cache_creation_tokens: facts.cache_creation_tokens,
            reasoning_tokens: facts.reasoning_tokens,
            output_tokens: facts.output_tokens,
            finish_reason: facts.finish_reason.clone(),
            latency_ms: facts.latency_ms,
            config_hash: facts.config_hash.clone(),
            served_provider: facts.served_provider.clone(),
            served_model: facts.served_model.clone(),
            tools: Vec::new(),
        });
    }

    fn on_tool_call_timed(&self, facts: &ToolCallFacts) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pending) = state.pending.as_mut() {
            pending.tools.push(ToolTraceFact {
                name: facts.name.clone(),
                latency_ms: facts.latency_ms,
                is_error: facts.is_error,
                bytes_returned: u64::try_from(facts.bytes_returned).unwrap_or(u64::MAX),
                command: facts.command.clone(),
                target_path: facts.target_path.clone(),
            });
        }
        // No pending step: a tool dispatch outside a model step
        // cannot be attributed to a record and is dropped. The core
        // loop only dispatches tools after a step, so this is a
        // defensive no-op, not an expected path.
    }

    fn on_review_finished(&self, facts: &ReviewFacts) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.flush_locked(&mut state);
        if let Some(last) = state.finished.last_mut() {
            last.reviews.push(ReviewTraceFact::from_facts(facts));
        }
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
            cache_creation_tokens: None,
            reasoning_tokens: None,
            output_tokens: Some(9),
            model_latency_ms: Some(3),
            tools: vec![ToolTraceFact {
                name: "fs.write".to_owned(),
                latency_ms: 1,
                is_error: false,
                bytes_returned: 57,
                command: String::new(),
                target_path: String::new(),
            }],
            finish_reason: "tool_calls".to_owned(),
            config_hash: "cfg-hash-sample".to_owned(),
            served_provider: "fake-provider".to_owned(),
            served_model: "fake-model".to_owned(),
            reviews: Vec::new(),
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
        assert_eq!(value["cache_creation_tokens"], serde_json::Value::Null);
        assert_eq!(value["reasoning_tokens"], serde_json::Value::Null);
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

    /// Poison recovery (T29): a thread that panics while holding
    /// the recorder lock must not wedge later trace calls. The old
    /// `lock().expect(..)` code panicked on every subsequent call;
    /// this test fails there and passes with `into_inner` recovery.
    #[test]
    fn recorder_recovers_from_poisoned_lock() {
        let recorder = std::sync::Arc::new(TraceRecorder::new("sess-poison", 0, "fake-model"));
        let holder = std::sync::Arc::clone(&recorder);
        let joined = std::thread::spawn(move || {
            let _state = holder.state.lock().unwrap_or_else(|e| e.into_inner());
            panic!("simulated panic while holding the trace lock");
        })
        .join();
        assert!(joined.is_err(), "holder thread must have panicked");
        // Recording still works after the poison.
        recorder.on_model_step_finished(&ModelStepFacts {
            step: 0,
            input_tokens: Some(3),
            output_tokens: Some(1),
            cache_read_tokens: None,
            finish_reason: "stop".to_owned(),
            latency_ms: 1,
            config_hash: String::new(),
            cache_creation_tokens: None,
            reasoning_tokens: None,
            served_provider: String::new(),
            served_model: String::new(),
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "fs.read".to_owned(),
            is_error: false,
            latency_ms: 1,
            bytes_returned: 2,
            command: String::new(),
            target_path: String::new(),
        });
        let records = recorder.finish();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].session_id, "sess-poison");
        assert_eq!(records[0].tools.len(), 1);
        assert_eq!(records[0].tools[0].name, "fs.read");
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
            cache_creation_tokens: Some(5),
            reasoning_tokens: Some(3),
            served_provider: "exp-fallback".to_owned(),
            served_model: "exp-model".to_owned(),
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "fs.read".to_owned(),
            is_error: false,
            latency_ms: 1,
            bytes_returned: 12,
            command: String::new(),
            target_path: String::new(),
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "fs.write".to_owned(),
            is_error: true,
            latency_ms: 5,
            bytes_returned: 30,
            command: String::new(),
            target_path: "src/new.rs".to_owned(),
        });
        recorder.on_model_step_finished(&ModelStepFacts {
            step: 1,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            finish_reason: "stop".to_owned(),
            latency_ms: 1,
            config_hash: "turn-cfg-hash".to_owned(),
            cache_creation_tokens: None,
            reasoning_tokens: None,
            served_provider: String::new(),
            served_model: String::new(),
        });
        recorder.on_tool_call_timed(&ToolCallFacts {
            name: "shell.run".to_owned(),
            is_error: false,
            latency_ms: 9,
            bytes_returned: 3,
            command: "cargo test".to_owned(),
            target_path: String::new(),
        });
        let records = recorder.finish();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].session_id, "sess-1");
        assert_eq!(records[0].model, "fake-model");
        assert_eq!(records[0].input_tokens, Some(10));
        assert_eq!(records[0].output_tokens, Some(4));
        // Reported cache read maps through; unreported stays None.
        assert_eq!(records[0].cached_input_tokens, Some(7));
        // Creation count maps through too (pc28); unreported stays None.
        assert_eq!(records[0].cache_creation_tokens, Some(5));
        assert_eq!(records[0].reasoning_tokens, Some(3));
        assert_eq!(records[0].model_latency_ms, Some(2));
        // D7: served-by pair lands on the record (fallback, not requested label).
        assert_eq!(records[0].served_provider, "exp-fallback");
        assert_eq!(records[0].served_model, "exp-model");
        assert_eq!(records[0].tools.len(), 2);
        assert_eq!(records[0].tools[1].name, "fs.write");
        assert!(records[0].tools[1].is_error);
        assert_eq!(records[0].tools[1].bytes_returned, 30);
        // Second step: unreported tokens stay None; the shell dispatch
        // carries its command and an empty target_path (Wave 4).
        assert_eq!(records[1].input_tokens, None);
        assert_eq!(records[1].cached_input_tokens, None);
        assert_eq!(records[1].cache_creation_tokens, None);
        assert_eq!(records[1].tools.len(), 1);
        assert_eq!(records[1].tools[0].command, "cargo test");
        assert_eq!(records[1].tools[0].target_path, "");
        // Wave 4: fs.write dispatches carry their target path.
        assert_eq!(records[0].tools[1].target_path, "src/new.rs");
        assert_eq!(records[1].finish_reason, "stop");
        // Additive pc28 fields: non-shell facts carry no command and
        // the (unreported) creation count stays honest None.
        assert_eq!(records[0].tools[1].command, "");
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
            cache_creation_tokens: None,
            reasoning_tokens: None,
            served_provider: String::new(),
            served_model: String::new(),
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

    #[test]
    fn cache_creation_missing_in_old_jsonl_parses_as_unknown() {
        // Pre-pc28 trace lines (no cache_creation_tokens / command
        // keys) stay readable: creation = None (unknown), command =
        // "" (unclassifiable), never fabricated values.
        let mut value: serde_json::Value =
            serde_json::from_str(&sample_record().to_jsonl_line()).expect("json");
        let obj = value.as_object_mut().expect("object");
        obj.remove("cache_creation_tokens");
        obj.remove("command");
        let line = serde_json::to_string(&value).expect("reserialize");
        let parsed = TurnTraceRecord::from_jsonl_line(&line).expect("old line parses");
        assert_eq!(parsed.cache_creation_tokens, None);
        assert_eq!(parsed.tools[0].command, "");
    }

    #[test]
    fn cargo_classification_keys_on_shell_name_and_command() {
        let fact = |name: &str, command: &str| ToolTraceFact {
            name: name.to_owned(),
            latency_ms: 1,
            is_error: false,
            bytes_returned: 0,
            command: command.to_owned(),
            target_path: String::new(),
        };
        assert!(is_cargo_tool_fact(&fact("shell.run", "cargo test -p x")));
        assert!(is_cargo_tool_fact(&fact("shell.run", "verify: cargo test")));
        assert!(is_cargo_tool_fact(&fact(
            "code.exec",
            "/usr/bin/cargo check"
        )));
        assert!(is_cargo_tool_fact(&fact("shell.run", "cargo")));
        // Classifiable shell, but not cargo.
        assert!(!is_cargo_tool_fact(&fact("shell.run", "ls -la")));
        assert!(!is_cargo_tool_fact(&fact("shell.run", "echo cargo test")));
        assert!(!is_cargo_tool_fact(&fact("shell.run", "verify: ls")));
        // No command fact: never a guess from the tool name.
        assert!(!is_cargo_tool_fact(&fact("shell.run", "")));
        // A cargo-looking string on a non-shell tool never counts.
        assert!(!is_cargo_tool_fact(&fact("fs.grep", "cargo test")));
    }

    #[test]
    fn turn_decomposition_sums_model_tool_and_cargo_time() {
        let mut first = sample_record();
        first.model_latency_ms = Some(100);
        first.tools = vec![
            ToolTraceFact {
                name: "shell.run".to_owned(),
                latency_ms: 900,
                is_error: false,
                bytes_returned: 10,
                command: "cargo test -p x".to_owned(),
                target_path: String::new(),
            },
            ToolTraceFact {
                name: "fs.read".to_owned(),
                latency_ms: 100,
                is_error: false,
                bytes_returned: 10,
                command: String::new(),
                target_path: String::new(),
            },
        ];
        let mut second = sample_record();
        second.model_latency_ms = Some(50);
        second.tools = vec![ToolTraceFact {
            name: "shell.run".to_owned(),
            latency_ms: 300,
            is_error: false,
            bytes_returned: 10,
            command: "ls".to_owned(),
            target_path: String::new(),
        }];
        let d = turn_decomposition(&[first, second]);
        assert_eq!(d.model_latency_ms, Some(150));
        assert_eq!(d.tool_latency_ms, Some(1300));
        assert_eq!(d.cargo_tool_latency_ms, Some(900));
        assert_eq!(d.tool_dispatches, 3);
        assert_eq!(d.cargo_dispatches, 1);
        let share = d.cargo_share_of_tool_time.expect("share present");
        assert!((share - 900.0 / 1300.0).abs() < 1e-12, "share {share}");
    }

    #[test]
    fn turn_decomposition_honest_none_without_facts() {
        // No records at all: every component unknown, not zero.
        let d = turn_decomposition(&[]);
        assert_eq!(d.model_latency_ms, None);
        assert_eq!(d.tool_latency_ms, None);
        assert_eq!(d.cargo_tool_latency_ms, None);
        assert_eq!(d.cargo_share_of_tool_time, None);
        assert_eq!(d.tool_dispatches, 0);
        // Tool facts but no shell command fact (pre-pc28 shape):
        // cargo stays None — unclassifiable, not measured zero.
        let mut rec = sample_record();
        rec.tools = vec![ToolTraceFact {
            name: "shell.run".to_owned(),
            latency_ms: 40,
            is_error: false,
            bytes_returned: 1,
            command: String::new(),
            target_path: String::new(),
        }];
        let d = turn_decomposition(&[rec]);
        assert_eq!(d.tool_latency_ms, Some(40));
        assert_eq!(d.cargo_tool_latency_ms, None);
        assert_eq!(d.cargo_share_of_tool_time, None);
        // Classifiable shell command, but not cargo: measured zero.
        let mut rec = sample_record();
        rec.tools = vec![ToolTraceFact {
            name: "shell.run".to_owned(),
            latency_ms: 40,
            is_error: false,
            bytes_returned: 1,
            command: "ls".to_owned(),
            target_path: String::new(),
        }];
        let d = turn_decomposition(&[rec]);
        assert_eq!(d.cargo_tool_latency_ms, Some(0));
        assert_eq!(d.cargo_share_of_tool_time, Some(0.0));
    }

    #[test]
    fn trace_retry_rate_counts_steps_without_file_change() {
        // <2 steps: no retry opportunity -> None.
        assert_eq!(trace_retry_rate(&[]), None);
        assert_eq!(trace_retry_rate(&[sample_record()]), None);
        let step = |tools: Vec<ToolTraceFact>| TurnTraceRecord {
            tools,
            ..sample_record()
        };
        let tool = |name: &str| ToolTraceFact {
            name: name.to_owned(),
            latency_ms: 1,
            is_error: false,
            bytes_returned: 1,
            command: String::new(),
            target_path: String::new(),
        };
        // Step 1 writes with fs.write (not counted: tail-only),
        // step 2 only reads (retry), step 3 runs shell (retry:
        // shell never counts as a file change by fact).
        let records = vec![
            step(vec![tool("fs.write")]),
            step(vec![tool("fs.read")]),
            step(vec![tool("shell.run")]),
        ];
        assert_eq!(trace_retry_rate(&records), Some(1.0));
        // A writing tail step lowers the rate: 1 of 2 retries.
        let records = vec![
            step(vec![tool("fs.read")]),
            step(vec![tool("fs.edit")]),
            step(vec![tool("fs.grep")]),
        ];
        assert_eq!(trace_retry_rate(&records), Some(0.5));
    }
}
