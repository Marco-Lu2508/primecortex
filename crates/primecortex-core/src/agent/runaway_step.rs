//! Step-level runaway orchestration (W5 T33 refactor): the
//! degenerate-stream guards, per-turn runaway state and the
//! length/degenerate aftermath, extracted from `turn.rs` so the
//! turn loop keeps only thin call sites. Detector math and
//! telemetry types live in `runaway.rs`; this module wires them
//! into a turn step.

use super::*;

/// Per-attempt degenerate detectors for the text and thinking
/// channels (fresh per stream attempt; the retry attempt starts
/// clean). On a text trip the full accumulated text is truncated
/// back to the guard's keep offset (degenerate tail discarded);
/// thinking text is never stored, only counted for the aborted
/// budget estimate.
#[derive(Debug, Default)]
pub(super) struct DegenerateGuards {
    text: DegenerateGuard,
    thinking: DegenerateGuard,
    thinking_chars: usize,
    discarded_text_chars: usize,
    tripped: bool,
}

impl DegenerateGuards {
    /// Observe one text delta (already pushed onto `full`);
    /// truncates `full` to the keep prefix and returns `true`
    /// when the text degenerated.
    pub(super) fn observe_text(&mut self, delta: &str, full: &mut String) -> bool {
        let Some(keep_in_buffer) = self.text.observe(delta) else {
            return false;
        };
        let prefix = full.len().saturating_sub(self.text.buffer_len());
        let keep = (prefix + keep_in_buffer).min(full.len());
        self.discarded_text_chars = full.get(keep..).map_or(0, |s| s.chars().count());
        full.truncate(keep);
        self.tripped = true;
        true
    }

    /// Observe one thinking delta; `true` when thinking degenerated.
    pub(super) fn observe_thinking(&mut self, delta: &str) -> bool {
        self.thinking_chars += delta.chars().count();
        if self.thinking.observe(delta).is_some() {
            self.tripped = true;
            return true;
        }
        false
    }

    /// Whether either channel tripped this attempt.
    pub(super) const fn tripped(&self) -> bool {
        self.tripped
    }

    /// Chars to charge to budgets for the aborted attempt:
    /// discarded text tail + all thinking observed this attempt.
    fn discarded_chars(&self) -> usize {
        self.discarded_text_chars + self.thinking_chars
    }
}

/// Speculative dispatch handles of one streamed attempt (the
/// turn loop's per-step handle type, spelled out here).
pub(super) type SpeculativeHandles =
    Vec<Option<tokio::task::JoinHandle<(primecortex_types::ToolOutput, std::time::Duration)>>>;

/// Per-turn runaway state (W5 T33): telemetry counters plus the
/// per-step degenerate retry/stop flags. `note` runs once per
/// finished step stream and re-arms the one-retry budget for the
/// next step.
#[derive(Debug, Default)]
pub(super) struct RunawayStepState {
    /// Telemetry counters threaded into every turn outcome.
    pub(super) runaway: RunawayTelemetry,
    retry_done: bool,
    stop: bool,
}

impl RunawayStepState {
    /// Fold one finished step stream into telemetry (reported
    /// output max, length finishes) and re-arm the degenerate
    /// one-retry budget for the next step.
    pub(super) fn note(&mut self, step_output: Option<u32>, saw_done: bool, finish_reason: &str) {
        self.runaway.note_step_output(step_output);
        if saw_done && is_length_finish(finish_reason) {
            self.runaway.finish_length += 1;
        }
        self.retry_done = false;
    }

    /// Whether the corrective note applies to the next attempt
    /// (a degenerate trip already consumed this step's retry).
    pub(super) const fn retry_done(&self) -> bool {
        self.retry_done
    }

    /// Whether the current step degenerated twice and must stop.
    pub(super) const fn degenerate_stop(&self) -> bool {
        self.stop
    }

    /// Abort a tripped stream attempt: speculative dispatches
    /// never land, calls are cleared with the aborted attempt,
    /// the aborted partial folds into usage as a chars/4 estimate
    /// (no `Done` will ever arrive for it, so budgets must not
    /// lose it), and the step either retries once or stops.
    pub(super) fn apply_trip(
        &mut self,
        guards: &DegenerateGuards,
        handles: &mut SpeculativeHandles,
        usage: &mut UsageAccounting,
        calls: &mut Vec<ToolCall>,
    ) {
        for h in handles.drain(..).flatten() {
            h.abort();
        }
        let estimate = estimate_aborted_tokens(guards.discarded_chars());
        if estimate > 0 {
            usage.observe(&ProviderEvent::Done {
                finish_reason: String::new(),
                prompt_tokens: None,
                completion_tokens: Some(estimate),
            });
        }
        self.runaway.degenerate_aborts += 1;
        calls.clear();
        if self.retry_done {
            self.stop = true;
        } else {
            self.retry_done = true;
        }
    }
}

/// System prompt for one attempt: the corrective note is appended
/// only on the single degenerate retry.
pub(super) fn corrective_system(system: &str, retry_done: bool) -> String {
    if retry_done {
        format!("{system}\n\n{DEGENERATE_CORRECTIVE_NOTE}")
    } else {
        system.to_owned()
    }
}

impl Agent {
    /// One streamed text delta: notify the observer, append to
    /// the step text, then run the degenerate guard. `true` =
    /// tripped (caller breaks the stream loop).
    pub(super) fn observe_text_delta(
        &self,
        t: &str,
        turn_text: &mut String,
        guards: &mut DegenerateGuards,
    ) -> bool {
        if let Some(observer) = &self.observer {
            observer.on_text_delta(t);
        }
        turn_text.push_str(t);
        guards.observe_text(t, turn_text)
    }

    /// One streamed thinking delta: notify the observer, then
    /// run the degenerate guard. `true` = tripped.
    pub(super) fn observe_thinking_delta(&self, t: &str, guards: &mut DegenerateGuards) -> bool {
        if let Some(observer) = &self.observer {
            observer.on_thinking_delta(t);
        }
        guards.observe_thinking(t)
    }
}
