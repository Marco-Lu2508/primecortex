//! Runaway-output guard (W5 T33): the default per-call output cap,
//! length-truncation recovery texts and the streaming
//! degenerate-repetition detector.
//!
//! Why the cap default exists: live bank rows showed single steps
//! generating 65k-69k output tokens against a provider default
//! (no cap was sent), costing minutes of wall time per runaway
//! step. [`DEFAULT_MAX_OUTPUT_TOKENS`] bounds one model call while
//! staying far above legitimate answers and large tool arguments
//! (a 16k-token call carries roughly 64k characters of text).

use std::collections::HashMap;

/// Default per-call output cap sent as `max_tokens`
/// ([`AgentConfig::max_output_tokens`]): 16384 tokens. Large enough
/// for legitimate big tool arguments and long answers (normal
/// steps use 1.5-3k), small enough that one runaway step cannot
/// burn a provider-default 64k+ generation. Explicit `None`/`0`
/// (flag/env/config) restores the provider default.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;

/// Max length-truncation recoveries per turn; the next length
/// finish stops the turn honestly as `output_truncated`.
pub const MAX_TRUNCATION_RECOVERIES: u32 = 2;

/// Word n-gram length of the repetition detector (`n`). Eight words
/// span beyond repeated structured-data key prefixes (e.g. JSON object
/// records with distinct payloads) while still catching looping prose
/// and repeated short cycles inside [`DEGENERATE_WORD_WINDOW`].
pub const DEGENERATE_WORD_NGRAM: usize = 8;
/// A word n-gram trips the detector when it occurs MORE than this
/// many times inside [`DEGENERATE_WORD_WINDOW`] words (`K`).
pub const DEGENERATE_WORD_REPEATS: usize = 10;
/// Sliding word window examined by the detector (`W`, roughly
/// 400 words ≈ 500 tokens of tail).
pub const DEGENERATE_WORD_WINDOW: usize = 400;
/// Identical non-short lines trip the detector when they occur
/// MORE than this many times among the last
/// [`DEGENERATE_LINE_WINDOW`] lines.
pub const DEGENERATE_LINE_REPEATS: usize = 10;
/// Lines examined by the line rule.
pub const DEGENERATE_LINE_WINDOW: usize = 40;
/// Identical-character run length that trips the detector.
pub const DEGENERATE_CHAR_RUN: usize = 128;
/// Whitespace run length that trips the detector (wider ceiling:
/// indentation and blank padding are legitimate in moderation).
pub const DEGENERATE_WHITESPACE_RUN: usize = 256;

/// Corrective system note appended to the single degenerate retry.
pub const DEGENERATE_CORRECTIVE_NOTE: &str = "Note: your previous attempt degenerated \
into repetitive output and was stopped. Do not repeat phrases, lines, or \
characters. Answer concisely, or make the tool call directly.";

/// Per-turn runaway telemetry (T33 item 4): what the guard saw and
/// did during one turn. Carried on the turn outcome; the bench row
/// note and `primecortex run --mode json` render the same fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunawayTelemetry {
    /// Largest provider-reported completion tokens of any single
    /// model step this turn (`0` when no step reported any —
    /// reported counts only, never estimated from text).
    pub max_step_output_tokens: u32,
    /// Steps that ended with a length finish reason
    /// (`length`/`max_tokens`, see [`is_length_finish`]).
    pub finish_length: u32,
    /// Streaming degenerate aborts (each abort discards the
    /// degenerate tail; the step retries once, a second trip in
    /// the same step stops the turn).
    pub degenerate_aborts: u32,
    /// Length-truncation recoveries applied this turn (bounded by
    /// [`MAX_TRUNCATION_RECOVERIES`]).
    pub truncation_recoveries: u32,
    /// Turn stopped as `output_truncated`: the recovery bound was
    /// exhausted by repeated length finishes (T33).
    pub output_truncated: bool,
    /// Turn stopped as `degenerate_output`: streamed output
    /// degenerated twice in one step (T33).
    pub degenerate_output: bool,
}

impl RunawayTelemetry {
    /// Fold one step's reported completion tokens into the max.
    pub fn note_step_output(&mut self, completion_tokens: Option<u32>) {
        if let Some(n) = completion_tokens {
            self.max_step_output_tokens = self.max_step_output_tokens.max(n);
        }
    }
}

/// Whether a canonical finish reason means the output was cut by
/// the per-call output limit: OpenAI-compatible `length`,
/// Anthropic/Gemini/Bedrock `max_tokens` (canonicalised lowercase).
#[must_use]
pub fn is_length_finish(reason: &str) -> bool {
    matches!(reason.trim(), "length" | "max_tokens")
}

/// Honest token estimate for aborted partial output, folded into
/// turn/session budgets when a stream is aborted before any
/// `Done` usage arrives: chars/4 ceiling, the same estimator the
/// compaction budget uses (`crate::compaction::estimate_tokens`).
/// This estimates only the ABORTED attempt's already-streamed text;
/// provider-reported counts elsewhere stay untouched.
#[must_use]
pub fn estimate_aborted_tokens(text_chars: usize) -> u32 {
    u32::try_from(text_chars.div_ceil(4)).unwrap_or(u32::MAX)
}

fn token_label(reported: Option<u32>, cap: Option<u32>) -> String {
    match reported.or(cap) {
        Some(n) => format!("{n} tokens"),
        None => "the per-call output limit".to_owned(),
    }
}

/// Tool-result text for a call cut by the length limit: the call
/// is NOT executed; the model is told to split the work.
#[must_use]
pub fn truncated_tool_call_text(tool: &str, reported: Option<u32>, cap: Option<u32>) -> String {
    format!(
        "tool {tool} not executed: your output was cut at {}; \
         split large writes into smaller calls and retry",
        token_label(reported, cap)
    )
}

/// User-side nudge after a plain-text answer was cut by the length
/// limit: the partial text is kept, the model continues concisely.
#[must_use]
pub fn truncated_continuation_text(reported: Option<u32>, cap: Option<u32>) -> String {
    format!(
        "Your previous reply was cut at {}. Continue concisely from where \
         you stopped, or act with a tool call instead of repeating the text.",
        token_label(reported, cap)
    )
}

/// How often a turn goes on after the model broke off without output.
pub const MAX_BROKEN_OFF_RECOVERIES: usize = 2;

/// Whether to ask the model to go on: it ended without text, without a
/// tool call and not with a normal stop. Gemini does that for a tool call
/// it could not write properly. A refusal stays a refusal.
#[must_use]
pub fn broke_off(finish_reason: &str, text: &str, recoveries: usize) -> bool {
    const FINAL: [&str; 9] = [
        "stop",
        "safety",
        "prohibited_content",
        "blocklist",
        "spii",
        "recitation",
        "content_filter",
        "refusal",
        "language",
    ];
    recoveries < MAX_BROKEN_OFF_RECOVERIES
        && text.trim().is_empty()
        && !finish_reason.is_empty()
        && !FINAL.contains(&finish_reason)
}

/// Marks notes to the model that the user did not write; the chat hides
/// them.
pub const HARNESS_NOTE: &str = "[harness] ";

/// User-side note after [`broke_off`].
#[must_use]
pub fn broken_off_text(finish_reason: &str) -> String {
    format!(
        "{HARNESS_NOTE}Your last reply ended without text or a valid tool call ({finish_reason}). If the \
         task is not finished, go on with one correct tool call. Otherwise say briefly what \
         you did and what is still open."
    )
}

/// Streaming degenerate-repetition detector over one text channel
/// (assistant text or thinking, kept separate so interleaved
/// channels cannot manufacture a false repeat).
///
/// [`DegenerateGuard::observe`] returns `Some(keep)` on a trip,
/// where `keep` is the byte offset INSIDE the guard buffer to
/// truncate back to (start of the offending pattern's first
/// occurrence in the examined window). The buffer keeps only a
/// bounded tail; [`DegenerateGuard::buffer_len`] lets the caller
/// map that offset onto its full accumulated text.
#[derive(Debug, Default)]
pub struct DegenerateGuard {
    buffer: String,
    chars: usize,
}

const MAX_TAIL_CHARS: usize = 16_384;

impl DegenerateGuard {
    /// Observe one streamed delta; `Some(keep_bytes)` when the
    /// buffered tail degenerated (see struct docs).
    pub fn observe(&mut self, delta: &str) -> Option<usize> {
        self.buffer.push_str(delta);
        self.chars += delta.chars().count();
        self.trim_front();
        self.char_run_trip()
            .or_else(|| self.word_trip())
            .or_else(|| self.line_trip())
    }

    /// Current buffered tail length in bytes.
    #[must_use]
    pub fn buffer_len(&self) -> usize {
        self.buffer.len()
    }

    fn trim_front(&mut self) {
        if self.chars <= MAX_TAIL_CHARS {
            return;
        }
        let excess = self.chars - MAX_TAIL_CHARS / 2;
        let byte_idx = self
            .buffer
            .char_indices()
            .nth(excess)
            .map_or(self.buffer.len(), |(i, _)| i);
        // SAFETY-UTF8: `byte_idx` comes from `char_indices`/`len()`.
        #[allow(clippy::string_slice)]
        let dropped = self.buffer[..byte_idx].chars().count();
        self.chars -= dropped;
        self.buffer.drain(..byte_idx);
    }

    fn char_run_trip(&self) -> Option<usize> {
        let mut run_char: Option<char> = None;
        let mut run_start = 0usize;
        let mut run_len = 0usize;
        for (idx, ch) in self.buffer.char_indices() {
            if Some(ch) == run_char {
                run_len += 1;
            } else {
                run_char = Some(ch);
                run_start = idx;
                run_len = 1;
            }
            let limit = if ch.is_whitespace() {
                DEGENERATE_WHITESPACE_RUN
            } else {
                DEGENERATE_CHAR_RUN
            };
            if run_len >= limit {
                return Some(run_start);
            }
        }
        None
    }

    fn word_trip(&self) -> Option<usize> {
        let spans = word_spans(&self.buffer);
        let start = spans.len().saturating_sub(DEGENERATE_WORD_WINDOW);
        let window = &spans[start..];
        if window.len() < DEGENERATE_WORD_NGRAM {
            return None;
        }
        let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
        for win in window.windows(DEGENERATE_WORD_NGRAM) {
            let mut key = String::new();
            for (_, word) in win {
                key.push_str(word);
                key.push('\u{1}');
            }
            let entry = counts.entry(key).or_insert((0, win[0].0));
            entry.0 += 1;
            if entry.0 > DEGENERATE_WORD_REPEATS {
                return Some(entry.1);
            }
        }
        None
    }

    fn line_trip(&self) -> Option<usize> {
        let lines = line_spans(&self.buffer);
        let start = lines.len().saturating_sub(DEGENERATE_LINE_WINDOW);
        let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
        for (offset, line) in &lines[start..] {
            let trimmed = line.trim();
            if trimmed.chars().count() < 8 {
                continue;
            }
            let entry = counts.entry(trimmed).or_insert((0, *offset));
            entry.0 += 1;
            if entry.0 > DEGENERATE_LINE_REPEATS {
                return Some(entry.1);
            }
        }
        None
    }
}

/// `(byte_offset, word)` spans of the whitespace-separated words.
fn word_spans(text: &str) -> Vec<(usize, &str)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                // SAFETY-UTF8: `s`/`idx` come from `char_indices`.
                #[allow(clippy::string_slice)]
                let word = &text[s..idx];
                spans.push((s, word));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        // SAFETY-UTF8: `s` comes from `char_indices`.
        #[allow(clippy::string_slice)]
        let word = &text[s..];
        spans.push((s, word));
    }
    spans
}

/// `(byte_offset, line)` spans split on `\n` (line excludes `\n`).
fn line_spans(text: &str) -> Vec<(usize, &str)> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for part in text.split('\n') {
        spans.push((offset, part));
        offset += part.len() + 1;
    }
    spans
}
