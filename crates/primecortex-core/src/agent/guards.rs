//! Loop guard, stall detection and quiet-stop classification.

use primecortex_types::{ContentPart, Message};

use super::*;

/// Loop-guard nudge threshold: the Nth identical (tool name,
/// canonical arguments) call within one turn is not dispatched;
/// the model receives [`loop_guard_nudge_text`] instead.
pub const LOOP_GUARD_NUDGE_AT: usize = 3;
/// Loop-guard abort threshold: at the Nth identical call the turn
/// aborts (`loop_guard_stopped`, `stop_reason() == "loop_guard"`).
pub const LOOP_GUARD_ABORT_AT: usize = 5;
/// The same for interactive tools (browser, terminal, desktop), whose
/// state changes on its own: watching a page while an opponent thinks or
/// a build runs is work. Only calls that brought the SAME result count;
/// a changed result starts over ([`StallTracker::saw_change`]).
pub const LOOP_GUARD_LIVE_NUDGE_AT: usize = 20;
/// Abort threshold for interactive tools.
pub const LOOP_GUARD_LIVE_ABORT_AT: usize = 40;
/// Steps without progress before a stall when the step looked at live
/// state (others: [`STALL_NO_PROGRESS_STEPS`]).
pub const STALL_LIVE_STEPS: usize = 20;
/// Per-turn `tool_search` budget (T28 F2): this many CONSECUTIVE
/// `tool_search` calls (no non-search call in between) may execute;
/// further consecutive searches are refused with
/// [`tool_search_budget_text`] naming the tools the earlier
/// searches activated. Varying the query does not reset the count
/// (the identical-arguments loop guard cannot see this shape).
pub const TOOL_SEARCH_BUDGET: usize = 3;
/// At this many consecutive `tool_search` calls the turn aborts
/// (`loop_guard_stopped`) with [`tool_search_budget_abort_text`]:
/// the model was told to call an activated tool and kept searching.
pub const TOOL_SEARCH_ABORT_AT: usize = 6;
/// Stall-detection thresholds (Masterplan 2.6), defined with the
/// other guardrail policy in `guardrails.rs` and re-exported here
/// next to the loop-guard thresholds they extend:
/// [`STALL_NO_PROGRESS_STEPS`] consecutive no-progress steps, or
/// [`STALL_IDENTICAL_ERRORS`] identical normalized errors in one
/// no-progress window, declare the first stall.
pub use crate::guardrails::{
    STALL_IDENTICAL_ERRORS, STALL_LONG_TOOL_EXEMPT, STALL_NO_PROGRESS_STEPS, StallMode,
};
/// Bounded concurrency for parallel read-only dispatch (Masterplan
/// 1.5): consecutive parallel-eligible calls of one batch run in
/// chunks of at most this many concurrent tool executions.
pub const MAX_PARALLEL_TOOL_CONCURRENCY: usize = 8;

/// Prompt-cache keepalive threshold (Masterplan 1.3, Aider pattern):
/// when no provider call has touched the cached prefix for this long
/// (typically because a tool ran for minutes), a minimal keepalive
/// request renews the Anthropic ephemeral cache TTL (5 minutes)
/// before the next real model step pays a full cache creation.
///
/// Honest tradeoffs, documented at the seam:
/// - Default **off** (`PRIMECORTEX_CACHE_KEEPALIVE=1` opts in, read
///   at [`Agent::new`]): a keepalive is a real provider call that
///   costs tokens (a cache read of the whole prefix plus up to 1
///   output token), so it must never fire silently.
/// - The free alternative would be a 1-hour TTL marker
///   (`cache_control` with `"ttl": "1h"` on the Anthropic wire),
///   which renews the breakpoint lifetime without any extra call;
///   our wire writes the default 5-minute ephemeral marker when
///   `PRIMECORTEX_PROMPT_CACHE=1`, so the opt-in keepalive stays the
///   (explicitly paid) renewal path. Switching the marker to 1h is
///   a wire-side decision left to a future change, not faked here.
/// - 4 minutes < 5-minute TTL leaves margin for the next real call.
pub const CACHE_KEEPALIVE_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(240);

/// Whether a keepalive env value opts in (only exact `"1"` after
/// trimming, mirroring the provider-side cache opt-ins).
pub(super) fn cache_keepalive_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// `PRIMECORTEX_CACHE_KEEPALIVE=1` read at [`Agent::new`].
pub(super) fn cache_keepalive_enabled_from_env() -> bool {
    cache_keepalive_enabled_from(std::env::var("PRIMECORTEX_CACHE_KEEPALIVE").ok().as_deref())
}

/// Keepalive decision (pure seam, unit-tested without real sleeps):
/// fire only when explicitly enabled, the provider actually writes
/// TTL breakpoints at all, and the elapsed time since the last
/// provider touch reached the threshold.
pub(super) fn cache_keepalive_due(
    enabled: bool,
    prompt_cache_enabled: bool,
    elapsed_since_touch: std::time::Duration,
    threshold: std::time::Duration,
) -> bool {
    enabled && prompt_cache_enabled && elapsed_since_touch >= threshold
}

/// Deterministic loop-guard nudge text fed to the model as the
/// tool result for a repeated identical call.
#[must_use]
pub fn loop_guard_nudge_text(tool: &str, count: usize) -> String {
    format!(
        "[loop-guard] {tool} was already called {count} times in this turn with \
         identical arguments; the repeated call was not executed. Repetition \
         detected — try a different approach: change the arguments, use a \
         different tool, or finish with a text answer."
    )
}

/// Deterministic loop-guard abort text recorded in the turn outcome
/// and in the tool result that closes the aborted call.
#[must_use]
pub fn loop_guard_abort_text(tool: &str, count: usize) -> String {
    format!(
        "[loop-guard] aborting turn: {tool} was called {count} times in this \
         turn with identical arguments and nothing new came back. No \
         further tool calls in this turn."
    )
}

/// Activated-tool list fragment for the tool_search budget texts:
/// the exact wire names to call now, or an honest fallback when no
/// search this turn activated anything new.
fn activated_names_fragment(activated: &[String]) -> String {
    if activated.is_empty() {
        "call a tool from your current tool list directly (not `tool_search`), \
         or finish with a text answer"
            .to_owned()
    } else {
        format!(
            "call one of the tools your earlier searches activated — {} — now by \
             its full name",
            activated.join(", ")
        )
    }
}

/// Deterministic budget-refusal text fed to the model as the tool
/// result for a `tool_search` call over the consecutive-search
/// budget ([`TOOL_SEARCH_BUDGET`]): the call is NOT executed.
#[must_use]
pub fn tool_search_budget_text(count: usize, activated: &[String]) -> String {
    format!(
        "[tool_search budget] tool_search was already called {count} times in a row \
         without calling another tool, so this search was not executed. Searching \
         again will not help: {} in your next step. Do not call tool_search again \
         until you have called one of them.",
        activated_names_fragment(activated)
    )
}

/// Deterministic budget-abort text recorded in the turn outcome and
/// in the tool result that closes the aborted call
/// ([`TOOL_SEARCH_ABORT_AT`] consecutive searches).
#[must_use]
pub fn tool_search_budget_abort_text(count: usize, activated: &[String]) -> String {
    let tail = if activated.is_empty() {
        "No tool was activated by those searches, so there is nothing left to search for."
            .to_owned()
    } else {
        format!(
            "Tools activated by those searches and never called: {}.",
            activated.join(", ")
        )
    };
    format!(
        "[tool_search budget] aborting turn: tool_search was called {count} times \
         in a row (budget {TOOL_SEARCH_BUDGET}, abort at {TOOL_SEARCH_ABORT_AT}); \
         the budget refusal was already shown twice and the pattern continued. \
         {tail} No further tool calls in this turn."
    )
}

/// Deterministic stall-nudge text appended to the step's last tool
/// result (Masterplan 2.6): the ONE explicit replan hint before a
/// stall abort. `reason` is `"no_progress_steps"` or
/// `"repeated_error"`; `error` is the normalized repeated error
/// when the error trigger fired.
#[must_use]
pub fn stall_nudge_text(reason: &str, error: Option<&str>) -> String {
    let detail = match (reason, error) {
        ("repeated_error", Some(e)) => {
            format!("the same error occurred {STALL_IDENTICAL_ERRORS} times: {e}")
        }
        ("repeated_error", None) => {
            format!("the same error occurred {STALL_IDENTICAL_ERRORS} times")
        }
        _ => format!(
            "{STALL_NO_PROGRESS_STEPS} consecutive steps brought no new information and no new effect"
        ),
    };
    format!(
        "[stall-detection] replan nudge: no progress detected ({detail}). \
         Stop repeating the current approach — replan now: read a file you have \
         not read yet, use a materially different tool or arguments, make an edit \
         with a real new diff, or finish with a text answer. Continued tool use \
         without new information or effect will abort this turn (stall_aborted)."
    )
}

/// Deterministic stall-abort text recorded in the turn outcome and
/// appended to the last tool result of the aborted step.
#[must_use]
pub fn stall_abort_text(reason: &str, error: Option<&str>) -> String {
    let detail = match (reason, error) {
        ("repeated_error", Some(e)) => {
            format!("the same error kept recurring ({STALL_IDENTICAL_ERRORS}x per window): {e}")
        }
        ("repeated_error", None) => "the same error kept recurring".to_owned(),
        _ => format!(
            "{STALL_NO_PROGRESS_STEPS} further steps without new information or effect after the replan nudge"
        ),
    };
    format!(
        "[stall-detection] aborting turn: stalled after the replan nudge — \
         {detail}; label stall_aborted. No further tool calls in this turn."
    )
}

/// Append a stall hint to the LAST tool result already in `history`
/// (the aborted/nudged step's final result): strings gain a hint
/// line, objects gain a `stall_hint` field, anything else is
/// wrapped. Appending to an existing result — instead of inventing
/// a tool message with a fake id — keeps the transcript well-formed
/// for every provider wire.
pub(super) fn append_tool_result_hint(history: &mut [Message], hint: &str) {
    for message in history.iter_mut().rev() {
        if message.role != Role::Tool {
            continue;
        }
        for part in &mut message.content {
            if let ContentPart::ToolResult { content, .. } = part {
                match content {
                    serde_json::Value::String(s) => {
                        if !s.is_empty() && !s.ends_with('\n') {
                            s.push('\n');
                        }
                        s.push_str(hint);
                    }
                    serde_json::Value::Object(map) => {
                        map.entry("stall_hint")
                            .or_insert_with(|| serde_json::Value::String(hint.to_owned()));
                    }
                    other => {
                        let old = std::mem::replace(other, serde_json::Value::Null);
                        *other = serde_json::json!({
                            "stall_hint": hint,
                            "content": old,
                        });
                    }
                }
            }
        }
        return;
    }
}

/// Whether a successful result carries no usable information/effect
/// at all: empty string/null/array/object. A single such result
/// never stalls a turn by itself — it only fails to count as
/// progress (see [`StallTracker`]).
pub(super) fn content_is_empty(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        serde_json::Value::Array(items) => items.is_empty(),
        serde_json::Value::Object(map) => map.is_empty(),
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => false,
    }
}

/// Whether a mutating call's result explicitly reports an empty
/// effect — the diffable case of Masterplan 2.6 ("Diff leer wenn
/// diffbar"): an empty string/null result, `replacements: 0`,
/// `changed: false`, or every present diff-shaped field
/// (`diff`/`patch`/`unified_diff`) empty. Tools that report no
/// diff information fall through to the effect-signature rule: a
/// new (args, result) signature counts as progress, a repeated one
/// does not. Honest limit: a mutating tool whose result is a bare
/// `"ok"` for both a real edit and a no-op write is indistinguishable
/// here — the signature then keys on the arguments (the intended
/// diff), so writing different content still counts as progress.
pub(super) fn result_reports_empty_effect(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return true;
            }
            if map.get("replacements").and_then(serde_json::Value::as_u64) == Some(0) {
                return true;
            }
            if map.get("changed").and_then(serde_json::Value::as_bool) == Some(false) {
                return true;
            }
            let mut saw_diff_field = false;
            let mut all_diff_fields_empty = true;
            for key in ["diff", "patch", "unified_diff"] {
                if let Some(v) = map.get(key) {
                    saw_diff_field = true;
                    let empty = match v {
                        serde_json::Value::String(s) => s.trim().is_empty(),
                        serde_json::Value::Array(items) => items.is_empty(),
                        serde_json::Value::Null => true,
                        _ => false,
                    };
                    if !empty {
                        all_diff_fields_empty = false;
                    }
                }
            }
            saw_diff_field && all_diff_fields_empty
        }
        _ => false,
    }
}

/// Result signature with echoed target fields removed: tools like
/// `fs.read` echo the raw `path` argument spelling (`./a.txt` vs
/// `a.txt`) in their result; that spelling is not new information
/// (the normalized target already keys the observation), so it must
/// not manufacture progress.
pub(super) fn stall_content_signature(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::Object(map) => {
            let stripped: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "path" | "file" | "target"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            canonical_arguments(&serde_json::Value::Object(stripped))
        }
        other => canonical_arguments(other),
    }
}

/// Range key of a read call's arguments (Opus Runde 3, Punkt 3):
/// the canonical rendering of any offset/range arguments present
/// (`offset`, `range`, line-range keys and plain `start`/`end`),
/// `""` when the call carries none. Chunked reads of one path
/// therefore form distinct observations even when their result
/// bytes coincide; re-reading the same range stays identical.
/// Only argument keys are read — a chunking API that hides its
/// range inside a nested object keyed differently is a documented
/// limit (its result signature still distinguishes real slices).
pub(super) fn read_range_key(arguments: &serde_json::Value) -> String {
    let Some(map) = arguments.as_object() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for key in [
        "offset",
        "limit",
        "range",
        "start_line",
        "end_line",
        "line_start",
        "line_end",
        "start",
        "end",
    ] {
        if let Some(value) = map.get(key) {
            parts.push(format!("{key}={}", canonical_arguments(value)));
        }
    }
    parts.join(";")
}

pub(super) fn stall_hash(material: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    material.hash(&mut hasher);
    hasher.finish()
}

/// Per-step verdict of [`StallTracker::finish_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallVerdict {
    /// The step made progress; all stall counters reset.
    Progress,
    /// No progress this step, but no stall trigger yet.
    Continue,
    /// First stall: exactly one replan nudge is due (the caller
    /// appends [`stall_nudge_text`] to the last tool result).
    Nudge {
        /// `"no_progress_steps"` or `"repeated_error"`.
        reason: &'static str,
        /// Normalized repeated error, when the error trigger fired.
        error: Option<String>,
    },
    /// Second stall after the nudge without intervening progress:
    /// abort honestly (`stall_aborted`).
    Abort {
        /// `"no_progress_steps"` or `"repeated_error"`.
        reason: &'static str,
        /// Normalized repeated error, when the error trigger fired.
        error: Option<String>,
    },
}

/// Progress tracker for stall detection (Masterplan 2.6), fed once
/// per tool result via [`StallTracker::note_call`] (from
/// `finish_tool_result`, in batch order) and judged once per step
/// via [`StallTracker::finish_step`].
///
/// Progress rules (per executed, non-error call):
/// - mutating: the effect signature `(tool, hash(canonical args +
///   canonical result))` is new this turn and the result does not
///   report an empty effect (see [`result_reports_empty_effect`]),
///   OR the call touches a normalized target path no mutating call
///   touched before — a new file changed is progress even when a
///   tool reports a generic `"ok"`.
/// - read-only: the observation `(tool, normalized targets,
///   range key, result signature)` is new this turn. The range
///   key (see [`read_range_key`]) makes chunked reads progress:
///   a different offset/range on the same path is a new slice
///   even when the returned bytes coincide, while re-reading the
///   same range with the same content is NOT progress.
///
/// Errors never count as progress. Identical normalized errors are
/// counted inside the current no-progress window (reset by any
/// progress step and after a nudge fires); loop-guard nudge texts
/// and cancellations are excluded — the identical-call guard owns
/// those patterns and runs before this tracker in every batch.
///
/// Limits (documented, not hidden): pure model thinking between
/// tool calls is invisible AND never judged — a text-only step
/// (pure reasoning, no tool calls) ends the turn cleanly and never
/// reaches [`StallTracker::finish_step`], so reasoning phases
/// cannot stall a turn however long they run; a step in which an
/// executed tool ran at least [`STALL_LONG_TOOL_EXEMPT`] is exempt
/// (its window freezes — polling a long-running tool is work, not
/// a stall; the exemption keys on the harness-measured dispatch
/// latency fed via [`StallTracker::note_call_timed`], and a long
/// tool that brings new information still counts as progress);
/// non-deterministic results (timestamps, random ids, counters)
/// always look new and can evade detection; a mutating tool that
/// reports neither a diff nor distinguishable results is judged by
/// its arguments signature only.
#[derive(Debug, Default)]
pub struct StallTracker {
    seen_observations: std::collections::HashSet<(String, String, u64)>,
    seen_effects: std::collections::HashSet<(String, u64)>,
    seen_mutated_targets: std::collections::HashSet<String>,
    steps_since_progress: usize,
    error_counts: std::collections::HashMap<String, usize>,
    nudged: bool,
    step_progress: bool,
    step_long_tool: bool,
    step_live: bool,
    last_results: std::collections::HashMap<(String, u64), u64>,
    changed: std::collections::HashSet<(String, u64)>,
}

impl StallTracker {
    /// A fresh tracker for one turn.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new model step: progress accumulates from its calls.
    pub fn begin_step(&mut self) {
        self.step_progress = false;
        self.step_long_tool = false;
        self.step_live = false;
    }

    /// The current step uses an interactive tool.
    pub fn note_live(&mut self) {
        self.step_live = true;
    }

    /// Whether the last run of this call returned something else than
    /// the run before. Asking resets it.
    pub fn saw_change(&mut self, signature: &(String, u64)) -> bool {
        self.changed.remove(signature)
    }

    /// Record one finished tool result of the current step.
    /// `executed` is the authoritative dispatch-entered flag from
    /// the finishing path (denied/nudged/malformed calls are not
    /// executed); `content` is the tool output before hooks.
    pub fn note_call(
        &mut self,
        call: &ToolCall,
        content: &serde_json::Value,
        is_error: bool,
        executed: bool,
        mutates: bool,
        cwd: &str,
    ) {
        self.note_call_timed(
            call,
            content,
            is_error,
            executed,
            mutates,
            cwd,
            Default::default(),
        );
    }

    /// [`StallTracker::note_call`] with the call's measured dispatch
    /// latency: an executed call at or over
    /// [`STALL_LONG_TOOL_EXEMPT`] marks the step long-tool-exempt
    /// (see the tracker docs); the call otherwise accounts exactly
    /// as in `note_call`.
    #[allow(clippy::too_many_arguments)]
    pub fn note_call_timed(
        &mut self,
        call: &ToolCall,
        content: &serde_json::Value,
        is_error: bool,
        executed: bool,
        mutates: bool,
        cwd: &str,
        latency: std::time::Duration,
    ) {
        if executed && latency >= STALL_LONG_TOOL_EXEMPT {
            self.step_long_tool = true;
        }
        if is_error {
            // Errors are never progress. Identical normalized
            // errors feed the stall trigger regardless of dispatch
            // (denied/malformed calls count too), except loop-guard
            // nudges and cancellations, which other mechanisms own.
            let normalized = primecortex_memory::expel::normalize_error_string(
                &tool_content_error_text(content),
            );
            if !normalized.is_empty()
                && !normalized.contains("loop-guard")
                && !normalized.contains("loop_guard")
                && !normalized.contains("cancelled")
                && !normalized.contains("canceled")
            {
                *self.error_counts.entry(normalized).or_insert(0) += 1;
            }
            return;
        }
        if !executed {
            return;
        }
        let signature = tool_call_signature(&call.name, &call.arguments);
        let result = stall_hash(&stall_content_signature(content));
        let before = self.last_results.insert(signature.clone(), result);
        if before.is_some_and(|b| b != result) {
            self.changed.insert(signature);
        }
        if mutates {
            if result_reports_empty_effect(content) {
                return;
            }
            let mut targets: Vec<String> = Vec::new();
            paths_from_json_value(&call.arguments, cwd, &mut targets);
            let new_target = targets
                .iter()
                .any(|t| !self.seen_mutated_targets.contains(t));
            for t in &targets {
                self.seen_mutated_targets.insert(t.clone());
            }
            let material = format!(
                "{}\n{}",
                canonical_arguments(&call.arguments),
                stall_content_signature(content)
            );
            let fresh_effect = self
                .seen_effects
                .insert((call.name.clone(), stall_hash(&material)));
            if fresh_effect || new_target {
                self.step_progress = true;
            }
        } else {
            if content_is_empty(content) {
                return;
            }
            let mut targets: Vec<String> = Vec::new();
            paths_from_json_value(&call.arguments, cwd, &mut targets);
            let target_key = format!(
                "{}\0{}",
                targets.join("\0"),
                read_range_key(&call.arguments)
            );
            let sig = stall_hash(&stall_content_signature(content));
            if self
                .seen_observations
                .insert((call.name.clone(), target_key, sig))
            {
                self.step_progress = true;
            }
        }
    }

    /// Judge the step that just finished and update the counters.
    pub fn finish_step(&mut self) -> StallVerdict {
        if self.step_progress {
            self.steps_since_progress = 0;
            self.error_counts.clear();
            self.nudged = false;
            return StallVerdict::Progress;
        }
        if self.step_long_tool {
            // Long-tool exemption (Opus Runde 3): a step whose tool
            // ran ≥ STALL_LONG_TOOL_EXEMPT (polling) is not counted
            // as no-progress — the window freezes (no increment, no
            // reset) and no trigger fires on this step.
            return StallVerdict::Continue;
        }
        self.steps_since_progress += 1;
        // Repeated-error trigger: most frequent normalized error in
        // this no-progress window (ties keep insertion-irrelevant
        // deterministic max by count, then lexicographic error so
        // the verdict text is stable).
        let repeated_error = self
            .error_counts
            .iter()
            .filter(|(_, count)| **count >= STALL_IDENTICAL_ERRORS)
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(error, _)| error.clone());
        let limit = if self.step_live {
            STALL_LIVE_STEPS
        } else {
            STALL_NO_PROGRESS_STEPS
        };
        let no_progress_trigger = self.steps_since_progress >= limit;
        if !no_progress_trigger && repeated_error.is_none() {
            return StallVerdict::Continue;
        }
        let (reason, error) = match &repeated_error {
            Some(e) => ("repeated_error", Some(e.clone())),
            None => ("no_progress_steps", None),
        };
        if !self.nudged {
            // Exactly ONE replan nudge per stall episode; counters
            // restart so the abort needs a second full trigger
            // (another K steps or another identical-error streak)
            // with no intervening progress.
            self.nudged = true;
            self.steps_since_progress = 0;
            self.error_counts.clear();
            StallVerdict::Nudge { reason, error }
        } else {
            StallVerdict::Abort { reason, error }
        }
    }
}

/// Canonical JSON rendering for loop-guard signatures: object keys
/// sorted recursively, so argument key order never creates or
/// hides a repeat. Arrays keep their order (order is meaning).
/// This is the one canonical rendering — it delegates to
/// [`crate::guardrails::canonical_args`] (finding A20 removed the
/// duplicate implementation that lived here).
#[must_use]
pub fn canonical_arguments(value: &serde_json::Value) -> String {
    crate::guardrails::canonical_args(value)
}

/// Loop-guard signature for one call: (tool name, hash of the
/// canonical arguments). Hashing keeps per-turn counting cheap for
/// large arguments (e.g. file writes) without storing them again.
#[must_use]
pub fn tool_call_signature(name: &str, arguments: &serde_json::Value) -> (String, u64) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    canonical_arguments(arguments).hash(&mut hasher);
    (name.to_owned(), hasher.finish())
}

/// Quiet-stop classification (Finish-Gate light): a turn that ended
/// without cancellation, without any executed tool call, and with
/// empty/whitespace-only text. Such turns are a main failure mode
/// of small models (normal exit, empty workdir, no substance) and
/// must never count as success in reflect/ExpeL.
#[must_use]
pub fn is_quiet_stop(text: &str, tools_run: &[String], cancelled: bool) -> bool {
    !cancelled && tools_run.is_empty() && text.trim().is_empty()
}
