//! Shared lesson-quality gate and ranking tiers (T35): one
//! validator every non-force lesson writer passes through
//! [`MemoryStore::upsert_lesson`](crate::lessons::MemoryStore::upsert_lesson),
//! the plumbing-parameter catalogue pattern (a) refuses, the
//! provenance/attribution ranking tier, and the
//! injected-but-unhelpful demotion counter.
//!
//! Validator rules (checked in this order, first failure wins):
//! 1. length: 20..=600 chars (`too_short` / `too_long`);
//! 2. no raw tool-result echoes: `→ ok:` / `→ error:` lines or a
//!    JSON object literal (`{"key":…}`) anywhere in the text;
//! 3. no tool-name chains: two or more dotted tool names joined
//!    by `->`/`→` (the T32 pattern-(c) junk shape);
//! 4. no plumbing-only change lessons: a `(keys: …)` list whose
//!    every key is an internal/plumbing parameter;
//! 5. no meta-tool subjects (T37): any token naming a
//!    bookkeeping tool (`memory.*`, `skill.*`, `todo.*`, … —
//!    the catalogue in [`crate::lesson_hygiene`]);
//! 6. no garbled command items (T37): in a workspace path
//!    lesson, a backticked item carrying `;`/`---` fragments or
//!    a lone leading flag; a bare `---` fragment token anywhere;
//! 7. no output-only path lessons (T37): a workspace path
//!    lesson ("go directly to …" / "short path …") naming an
//!    output-stem file (`answer.txt`, …) the agent itself
//!    writes;
//! 8. natural-language shape: at least three alphabetic words.
//!
//! `force` lessons (placebo/oracle seeding paths) stay exempt,
//! exactly as with the specificity gate — production writers
//! (discovered, sub-trajectory, distilled, agent-reported) are
//! all non-force and all pass through here.

use crate::lessons::Lesson;
use crate::store::MemoryStore;
use crate::store::api::{T_LESSONS, db_err, entry_key, write_tx};
use primecortex_types::Result;

/// Minimum lesson text length in chars (validator rule 1).
pub const LESSON_MIN_CHARS: usize = 20;
/// Maximum lesson text length in chars (validator rule 1); the
/// discovered/sub-trajectory writers already cap at 600.
pub const LESSON_MAX_CHARS: usize = 600;
/// Unhelpful injections (over-baseline, never followed) after
/// which a lesson is demoted out of retrieval (T35 item 5).
pub const LESSON_DEMOTE_AFTER_UNHELPFUL: i64 = 2;

/// Outcome of [`validate_lesson_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LessonQualityVerdict {
    /// True iff the text passes every rule.
    pub passed: bool,
    /// Short machine-readable reason (`"ok"` when passed).
    pub reason: String,
}

fn verdict(reason: &str) -> LessonQualityVerdict {
    LessonQualityVerdict {
        passed: reason == "ok",
        reason: reason.to_owned(),
    }
}

/// Whether an argument/flag key names only internal plumbing:
/// session/timeout/id/retry bookkeeping whose change teaches
/// nothing reusable (T35 item 2). Keys ending `_id`/`_ids` are
/// identifiers; `session`/`timeout` substrings cover the
/// `session_id`/`timeout_ms` spellings.
#[must_use]
pub fn is_plumbing_key(key: &str) -> bool {
    let lower = key.trim().trim_start_matches('-').to_ascii_lowercase();
    let bare = lower.trim_end_matches(['=', ':']);
    const PLUMBING: &[&str] = &[
        "session", "timeout", "id", "ids", "call", "request", "tab", "page", "window", "browser",
        "context", "target", "retry", "retries", "attempt", "attempts", "wait", "delay",
        "duration", "interval", "sleep",
    ];
    PLUMBING.contains(&bare)
        || bare.ends_with("_id")
        || bare.ends_with("_ids")
        || bare.contains("session")
        || bare.contains("timeout")
        || bare.contains("retry")
        || bare.contains("attempt")
}

/// Whether `token` (already whitespace-trimmed) looks like a
/// dotted tool name (`browser.cua`, `fs.write`, `shell.run`).
fn is_tool_like(token: &str) -> bool {
    let tok = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    !tok.contains(' ')
        && tok.len() >= 4
        && tok.contains('.')
        && tok
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && tok.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && !tok.starts_with('.')
        && !tok.ends_with('.')
        && tok.split('.').all(|seg| !seg.is_empty())
}

/// Whether `text` contains a JSON object literal echo: a `{`
/// followed (after optional whitespace) by a quoted key and a
/// `:` before the matching `}`.
fn contains_json_object(text: &str) -> bool {
    let bytes: Vec<char> = text.chars().collect();
    for i in 0..bytes.len() {
        if bytes[i] != '{' {
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != '"' {
            continue;
        }
        if let Some(off) = bytes[j + 1..].iter().position(|&c| c == ':') {
            let colon = j + 1 + off;
            if bytes[colon..].iter().take(80).any(|&c| c == '}') {
                return true;
            }
        }
    }
    false
}

/// Validate one candidate lesson text against every T35 quality
/// rule (see module docs). Pure and deterministic.
#[must_use]
pub fn validate_lesson_text(text: &str) -> LessonQualityVerdict {
    let chars = text.chars().count();
    if chars < LESSON_MIN_CHARS {
        return verdict("too_short (< 20 chars)");
    }
    if chars > LESSON_MAX_CHARS {
        return verdict("too_long (> 600 chars)");
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("\u{2192} ok:")
        || lower.contains("\u{2192} error:")
        || lower.contains("-> ok:")
        || lower.contains("-> error:")
    {
        return verdict("raw_tool_result_echo");
    }
    if text.trim_start().starts_with('{') || contains_json_object(text) {
        return verdict("json_object_echo");
    }
    // Tool-name chains: maximal runs of tool-like arrow segments.
    let normalized = text.replace('\u{2192}', " -> ");
    let mut run = 0usize;
    for segment in normalized.split(" -> ") {
        let first = segment.split_whitespace().next().unwrap_or("");
        if is_tool_like(first) {
            run += 1;
            if run >= 2 {
                return verdict("tool_name_chain");
            }
        } else {
            run = 0;
        }
    }
    // Plumbing-only changed-keys lists, e.g. `(keys: session)`.
    if let Some(open) = lower.find("(keys:") {
        let rest = &lower[open + 6..];
        if let Some(close) = rest.find(')') {
            let keys: Vec<&str> = rest[..close]
                .split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .collect();
            if !keys.is_empty() && keys.iter().all(|k| is_plumbing_key(k)) {
                return verdict("plumbing_only_change");
            }
        }
    }
    // T37 hygiene (see `lesson_hygiene`): meta-tool subjects,
    // garbled command items (path lessons also refuse lone
    // flags), output-only path lessons. Same checks at write
    // time and in `prune_invalid_lessons`.
    if crate::lesson_hygiene::contains_meta_tool(text) {
        return verdict("meta_tool_lesson");
    }
    let path_lesson = crate::lesson_hygiene::is_workspace_path_lesson(text);
    for item in crate::lesson_hygiene::backticked_items(text) {
        // T37 command hygiene is scoped to workspace path
        // lessons: there, an item must be one complete command.
        // Outside them a backticked snippet may legitimately
        // carry `;` (a Rust `pub mod <name>;` line in a
        // convention lesson) or be a lone changed flag.
        if path_lesson && crate::lesson_hygiene::path_item_is_garbled(&item) {
            return verdict("garbled_command_item");
        }
    }
    if text
        .split_whitespace()
        .any(crate::lesson_hygiene::token_is_garbled_fragment)
    {
        return verdict("garbled_command_item");
    }
    if crate::lesson_hygiene::path_lesson_names_output(text) {
        return verdict("output_only_path");
    }
    // T44 junk (batch/meta subjects, generic-container retries,
    // retry-only actions, entry-page-only paths, redacted
    // `<value>` placeholders): checked here so write, prune and
    // serving all refuse the same shapes.
    // T44: a BARE `<value>` placeholder (a redacted answer hop)
    // is refused. Two legitimate shapes pass: a backticked
    // template (`` `<setting>_ms = <value>` `` — a pattern the
    // reader fills from the task, and the token carrying it is
    // the LAST word of the span, so "backticked" is judged over
    // the span, not the whitespace token), and prose naming the
    // same value under any other key. A quoted navigation hop
    // (`'<value>'`) and a standalone un-backticked token refuse.
    let spans: Vec<String> = crate::lesson_hygiene::backticked_items(text)
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let in_template = spans.iter().any(|s| s.contains("<value>"));
    if !in_template
        && text.split_whitespace().any(|t| {
            let core = t.trim_matches(|c: char| {
                matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';' | ':')
            });
            core == "<value>" || core == "'<value>'"
        })
    {
        return verdict("redacted_value_placeholder");
    }
    let lower_retry = text.to_ascii_lowercase();
    let is_retry_lesson = lower_retry.contains("retry") || lower_retry.contains("try again");
    if is_retry_lesson
        && (crate::lesson_junk::is_batch_or_meta_subject(text)
            || crate::lesson_junk::keys_list_is_generic_containers(text))
    {
        return verdict("batch_or_meta_retry");
    }
    if crate::lesson_junk::action_is_only_retry(text) {
        return verdict("retry_only_action");
    }
    if crate::lesson_junk::path_names_only_entry_page(text) {
        return verdict("entry_page_only_path");
    }
    let words = text
        .split_whitespace()
        .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2)
        .count();
    if words < 3 {
        return verdict("not_natural_language_guidance");
    }
    verdict("ok")
}

/// Whether a lesson has been demoted by the attribution path
/// (T35 item 5): injected at least
/// [`LESSON_DEMOTE_AFTER_UNHELPFUL`] times in over-baseline
/// turns without ever being followed to a pass.
#[must_use]
pub fn lesson_is_demoted(lesson: &Lesson) -> bool {
    lesson.unhelpful_injections >= LESSON_DEMOTE_AFTER_UNHELPFUL && lesson.helpful == 0
}

/// Ranking tier (T35 item 4): 0 = serve first (agent-reported,
/// or positively attributed `helpful > harmful` with
/// `helpful >= 1`), 1 = other auto/verified lessons, 2 =
/// demoted (excluded from retrieval unless `force`).
#[must_use]
pub fn lesson_rank_tier(lesson: &Lesson) -> u8 {
    if lesson_is_demoted(lesson) {
        2
    } else if lesson.provenance.agent_reported
        || (lesson.helpful >= 1 && lesson.helpful > lesson.harmful)
    {
        0
    } else {
        1
    }
}

impl Lesson {
    /// Whether this lesson is demoted out of retrieval (see
    /// [`lesson_is_demoted`]).
    #[must_use]
    pub fn is_demoted(&self) -> bool {
        lesson_is_demoted(self)
    }

    /// Compact rendering of this lesson (T44): structured lessons
    /// render `When <situation>: <action> (<why>)`; others render
    /// their stored text verbatim.
    #[must_use]
    pub fn rendered_text(&self) -> String {
        crate::lesson_structure::render_structured(&self.structure, &self.text)
    }

    /// Whether this lesson may be injected at all: candidates
    /// (`injectable == false`) never render; `force` rows exempt.
    #[must_use]
    pub fn is_injectable(&self) -> bool {
        self.force || self.injectable
    }

    /// Presentation text (T44): the structured rendering when the
    /// lesson carries one, else the stored text. Injectors render
    /// this; `text` stays the canonical stored form.
    #[must_use]
    pub fn display_text(&self) -> String {
        self.rendered_text()
    }
}

impl MemoryStore {
    /// Record one injected-but-unhelpful turn for a lesson (T35
    /// item 5): the lesson rendered in a turn whose steps
    /// exceeded the task baseline with no followed evidence.
    /// One transaction increments `unhelpful_injections`;
    /// retrieval excludes the lesson once the counter reaches
    /// [`LESSON_DEMOTE_AFTER_UNHELPFUL`] with zero helpful.
    /// Unknown ids are an honest `NotFound`, mirroring
    /// `record_injection_outcome`.
    pub fn record_unhelpful_injection(&self, lesson_id: &str) -> Result<Lesson> {
        write_tx(self.db_handle(), |tx| {
            let Some(bytes) = tx.get(T_LESSONS, &entry_key(lesson_id)).map_err(db_err)? else {
                return Err(primecortex_types::PrimeCortexError::NotFound(format!(
                    "lesson not found: {lesson_id}"
                )));
            };
            let mut current: Lesson = serde_json::from_slice(&bytes).map_err(|e| {
                primecortex_types::PrimeCortexError::Storage(format!("lesson decode: {e}"))
            })?;
            current.unhelpful_injections += 1;
            tx.put_json(T_LESSONS, &entry_key(lesson_id), &current)
                .map_err(db_err)?;
            Ok(current)
        })
    }

    /// Delete every stored lesson whose text fails
    /// [`validate_lesson_text`] (T35 read-time cleanup for
    /// pre-gate stores; `force` rows included), returning the
    /// removed rows in store order. One transaction.
    pub fn prune_invalid_lessons(&self) -> Result<Vec<Lesson>> {
        write_tx(self.db_handle(), |tx| {
            let rows = tx.scan_prefix(T_LESSONS, b"").map_err(db_err)?;
            let mut removed: Vec<Lesson> = Vec::new();
            for (key, bytes) in rows {
                let lesson: Lesson = serde_json::from_slice(&bytes).map_err(|e| {
                    primecortex_types::PrimeCortexError::Storage(format!("lesson decode: {e}"))
                })?;
                if !validate_lesson_text(&lesson.text).passed {
                    tx.delete(T_LESSONS, &key).map_err(db_err)?;
                    removed.push(lesson);
                }
            }
            Ok(removed)
        })
    }
}
