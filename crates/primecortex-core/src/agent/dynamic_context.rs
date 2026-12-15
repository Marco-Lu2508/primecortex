//! Dynamic (per-turn) context injection: budget planning and assembly
//! of the learned-context suffix.

use primecortex_types::{ContentPart, Message, Role};

use super::*;

/// Inject the per-turn dynamic learning context (playbook, picked
/// skills, reflections, profile preferences) into a REQUEST CLONE of
/// the history: appended as a suffix to this turn's user message (the
/// one whose persisted text equals `turn_user_text`; falling back to
/// the last user message when compaction moved things around). The
/// persisted `history` itself stays clean and the stable system
/// prompt (personality + context files) is never mutated, so the
/// cached prefix (tools -> system -> history) stays byte-identical
/// across turns whose dynamic context differs. Within one turn the
/// same suffix is injected at every model call (stable per turn).
pub(super) fn inject_dynamic_context(
    messages: &mut [Message],
    dynamic: &str,
    turn_user_text: &str,
) {
    if dynamic.trim().is_empty() {
        return;
    }
    let pos = messages
        .iter()
        .rposition(|m| m.role == Role::User && m.plain_text() == turn_user_text)
        .or_else(|| messages.iter().rposition(|m| m.role == Role::User));
    if let Some(idx) = pos {
        messages[idx].content.push(ContentPart::Text {
            text: format!("\n\n{}", dynamic.trim()),
        });
    }
}

/// Append mid-turn lessons/hints onto the exact `Role::Tool` message
/// (or fallback last message when paged/compacted shifted indices) so the
/// turn-start `User` message stays 100% frozen across steps and prompt
/// caching stays append-only.
pub(super) fn inject_mid_turn_annexes(
    messages: &mut [Message],
    annexes: &[(usize, String)],
    indices_shifted: bool,
) {
    for (hist_idx, annex) in annexes {
        let trimmed = annex.trim();
        if trimmed.is_empty() {
            continue;
        }
        let target_idx = if !indices_shifted && *hist_idx < messages.len() {
            Some(*hist_idx)
        } else {
            messages
                .iter()
                .rposition(|m| m.role == Role::Tool)
                .or_else(|| messages.len().checked_sub(1))
        };
        if let Some(idx) = target_idx {
            messages[idx].content.push(ContentPart::Text {
                text: format!("\n\n{trimmed}"),
            });
        }
    }
}

/// Speculative read-only tool dispatch launched during `stream.next()` so
/// disk/network reads overlap with the tail of LLM streaming.
pub(super) async fn dispatch_tool_speculative(
    tools: Arc<ToolRegistry>,
    observer: Option<SharedTurnObserver>,
    ctx: ToolContext,
    call: ToolCall,
    cancel: CancellationToken,
) -> (primecortex_types::ToolOutput, std::time::Duration) {
    if let Some(obs) = &observer {
        obs.on_tool_started(&call.name, &call.arguments);
    }
    let started = std::time::Instant::now();
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => primecortex_types::ToolOutput::error(
            format!("tool {} cancelled", call.name)
        ),
        result = tools.dispatch(&ctx, &call) => match result {
            Ok(o) => o,
            Err(PrimeCortexError::NotFound(m)) => primecortex_types::ToolOutput::error(m),
            Err(e) => primecortex_types::ToolOutput::error(e.to_string()),
        },
    };
    if let Some(obs) = &observer {
        obs.on_tool_finished(&call.name, output.is_error);
        let preview: String = output.content.to_string().chars().take(600).collect();
        obs.on_tool_result(&call.name, output.is_error, &preview);
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let bytes_returned = serde_json::to_vec(&output.content).map_or(0, |v| v.len());
        obs.on_tool_call_timed(&ToolCallFacts {
            name: call.name.clone(),
            is_error: output.is_error,
            latency_ms,
            bytes_returned,
            command: if matches!(call.name.as_str(), "shell.run" | "code.exec") {
                call.arguments
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .unwrap_or_default()
            } else {
                String::new()
            },
        });
    }
    (output, started.elapsed())
}

/// Hard cap for learned content injected per turn, in Unicode
/// scalar characters (the dynamic user suffix: profile preferences,
/// skills, recall, harness notes, playbook and reflections).
///
/// The cap is 6_000 chars, roughly 1_500 tokens at the honest
/// estimate of [`LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE`]
/// (chars / 4 — a rough rule of thumb, not a tokenizer: real
/// tokenizers vary by ±30%+ by language/content, so the CHAR cap
/// is the enforced hard bound and the token figure is only its
/// documented equivalent). Items are allocated greedily in
/// priority order (preferences > skills > recall > harness
/// notes/playbook > reflections), atomically: an item that does
/// not fit the remaining budget is dropped whole (never
/// half-rendered) and the drop is logged (`included = false`) —
/// learned context never grows past this cap silently.
pub const MAX_LEARNED_CONTEXT_CHARS: usize = 6_000;

/// Legacy name of the dynamic-context cap (same hard bound as
/// [`MAX_LEARNED_CONTEXT_CHARS`]; kept so existing references and
/// docs stay accurate).
pub const MAX_DYNAMIC_CONTEXT_CHARS: usize = MAX_LEARNED_CONTEXT_CHARS;

/// Rough chars-per-token divisor for learned-context estimates:
/// estimated tokens = chars / 4 (see [`MAX_LEARNED_CONTEXT_CHARS`]
/// for why this is an estimate, not a tokenizer promise).
pub const LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Estimated token equivalent of the hard learned-context cap
/// (6_000 / 4 = 1_500 tokens).
pub const MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE: usize =
    MAX_LEARNED_CONTEXT_CHARS / LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE;

/// Pre-registered per-session injection budget (Opus Runde 7, Q3):
/// **hard cap of ≈ 1.5k tokens per session**. The enforced bound is
/// the char cap [`MAX_LEARNED_CONTEXT_CHARS`] (6_000 chars, applied
/// by the injection planner in [`Agent::build_turn_context`] via
/// `plan_injection_budget`/`MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE`
/// below); this alias names the same cap in the R7 unit so the
/// defaults table and the planner can never drift apart. It is a
/// PER-TURN rendered-context cap, re-applied every turn — the
/// session total therefore depends on turn count, and the R7
/// "per session" wording is honoured as the documented intended
/// reading (a stricter cross-turn ledger would be a behaviour
/// change, out of scope here). Existing tests pin
/// `MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE == 1_500`.
pub const INJECTION_BUDGET_TOKENS_PER_SESSION: usize = MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE;

/// Estimate the token count of `chars` learned-context characters
/// as `chars / 4` (ceiling). Honest limits: no tokenizer involved —
/// the estimate can be off by a third or more on real text; the
/// enforced bound is always the char cap itself.
#[must_use]
pub fn estimate_learned_context_tokens(chars: usize) -> usize {
    chars.div_ceil(LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE)
}

/// One learned-context candidate for the per-turn injection plan:
/// the unit the hard budget allocates and the injection log records.
/// `chars` estimates the item's rendered line(s) in Unicode scalars
/// (shared section headers excluded — the assembled total including
/// headers is still capped, see `render_planned_dynamic` callers).
/// `kind`/`provenance` map 1:1 onto `TurnInjection` fields.
pub(super) struct InjectionCandidate {
    pub(super) kind: &'static str,
    pub(super) item_id: String,
    pub(super) provenance: &'static str,
    pub(super) chars: usize,
}

/// Greedy atomic allocation of `budget` chars over candidates in
/// priority order: an item is included iff its estimated chars fit
/// the remaining budget (a later, smaller, lower-priority item may
/// still fit when a big item was skipped — priority decides who is
/// served first, not all-or-nothing per section). Returns one
/// include flag per candidate, in candidate order.
pub(super) fn plan_injection_budget(candidates: &[InjectionCandidate], budget: usize) -> Vec<bool> {
    let mut used = 0usize;
    candidates
        .iter()
        .map(|c| {
            if c.chars <= budget - used.min(budget) {
                used += c.chars;
                true
            } else {
                false
            }
        })
        .collect()
}

/// Extract up to 6 distinctive FTS5 search terms from a user prompt for passive
/// cross-session transcript recall (prioritizing identifiers, codes, and proper nouns).
pub(super) fn extract_session_recall_terms(prompt: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "neue",
        "session",
        "unabhängige",
        "welche",
        "welches",
        "welcher",
        "wie",
        "wann",
        "was",
        "wer",
        "wo",
        "warum",
        "heißt",
        "laut",
        "deinen",
        "deiner",
        "unser",
        "unsere",
        "unserem",
        "unserer",
        "für",
        "und",
        "oder",
        "aber",
        "mit",
        "von",
        "aus",
        "dem",
        "den",
        "der",
        "die",
        "das",
        "ein",
        "eine",
        "einen",
        "einem",
        "einer",
        "ist",
        "sind",
        "hat",
        "haben",
        "wird",
        "muss",
        "kann",
        "bitte",
        "kurz",
        "exakt",
        "genau",
        "aktuell",
        "aktuelle",
        "aktuellen",
        "diese",
        "dieser",
        "dieses",
        "woche",
        "inkl",
        "gibt",
        "the",
        "and",
        "for",
        "with",
        "what",
        "which",
        "when",
        "where",
        "who",
        "how",
        "our",
        "your",
        "from",
        "into",
        "about",
        "that",
        "this",
        "have",
        "does",
        "please",
        "new",
    ];
    let mut scored: Vec<(u8, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in prompt.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_' || c == '.')) {
        let tok = raw.trim_matches(|c: char| c == '.' || c == '-' || c == '_');
        if tok.len() < 3 {
            continue;
        }
        let lower = tok.to_lowercase();
        if STOP.contains(&lower.as_str()) || !seen.insert(lower.clone()) {
            continue;
        }
        let has_digit = tok.chars().any(|c| c.is_ascii_digit());
        let has_upper_or_dash = tok.contains('-')
            || tok.contains('_')
            || tok.chars().filter(|c| c.is_uppercase()).count() >= 2;
        let prio = if has_digit && has_upper_or_dash {
            3
        } else if has_upper_or_dash || has_digit {
            2
        } else if tok.len() >= 5 {
            1
        } else {
            0
        };
        if prio > 0 {
            // Quote hyphenated/dotted tokens for safe SQLite FTS5 matching
            let safe = if tok.contains('-') || tok.contains('.') {
                format!("\"{}\"", tok.replace('"', ""))
            } else {
                tok.to_owned()
            };
            scored.push((prio, safe));
        }
    }
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().take(6).map(|(_, t)| t).collect()
}

/// Assemble the dynamic learning blocks under
/// [`MAX_DYNAMIC_CONTEXT_CHARS`] with priority
/// preferences > skills > recall > playbook > reflections: blocks
/// are appended in that order and the tail (lowest priority first)
/// is truncated at the cap. Each block keeps its own rendering
/// (leading `\n\n##` header included).
pub(super) fn assemble_dynamic_context(
    prefs: &str,
    skills: &str,
    recall: &str,
    playbook: &str,
    reflections: &str,
) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for block in [prefs, skills, recall, playbook, reflections] {
        if block.is_empty() || used >= MAX_DYNAMIC_CONTEXT_CHARS {
            continue;
        }
        let remaining = MAX_DYNAMIC_CONTEXT_CHARS - used;
        let take: String = block.chars().take(remaining).collect();
        used += take.chars().count();
        out.push_str(&take);
    }
    out
}
