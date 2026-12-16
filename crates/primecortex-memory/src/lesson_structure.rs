//! Structured lesson parts (T44): the optional
//! `situation`/`action`/`why` decomposition of
//! [`Lesson`](crate::lessons::Lesson) and its evidence pointer, the
//! compact renderer, the `"When …:"` prefix parser agent-written
//! lessons go through, and the write-time generalisation that turns
//! task parameters into role slots. Pure functions — no store access
//! except the recurrence scan the contrast gate needs.
//!
//! Reconstruction rule (checked by tests): for a structured lesson,
//! `rendered_text()` equals `text` when both were built together.
//! A legacy lesson (empty structure) renders its stored `text`
//! verbatim, so pre-change rows serve exactly as before.

use crate::lessons::Lesson;
use crate::rank::normalize_text;
use primecortex_types::Result;
use serde::{Deserialize, Serialize};

/// Steering pointer from a lesson to the episode that produced it
/// (WikiTrace-style evidence link): the agent can re-derive the
/// claim from the cited slice instead of following it blindly.
/// `first_step`/`last_step` are indices into the turn's tool-call
/// sequence (calls that carried a result), 0-based relative to the
/// turn slice; `turn` counts episodes in the session, starting at 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonEvidence {
    /// Session that produced the lesson.
    pub session_id: String,
    /// Episode ordinal within the session (1-based).
    pub turn: i64,
    /// Index of the first evidence step in the turn slice.
    pub first_step: i64,
    /// Index of the last evidence step in the turn slice.
    pub last_step: i64,
}

/// Contrast evidence kinds that make an *auto-detected* lesson
/// injectable (`probation`, T44 item 3). Stored as a serde-default
/// string list (empty = no contrast yet = `candidate`). Agent-written
/// and verified lessons carry no gate and leave this empty.
pub const CONTRAST_IN_TURN_RECOVERY: &str = "in_turn_recovery";
/// The trajectory took the shortcut path and the turn was costly
/// (steps above the scope p50) — the exploration itself is contrast.
pub const CONTRAST_COSTLY_SHORTCUT: &str = "costly_shortcut";
/// The same normalised lesson was proposed by ≥2 sessions in the
/// same scope.
pub const CONTRAST_RECURRENCE: &str = "recurrence";

/// Structured parts of one lesson, held beside the canonical
/// `text` (see module docs): `text` is always the full rendered
/// lesson, so every existing reader keeps working unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonStructure {
    /// When the lesson applies (generalised), e.g. "`./tool` fails
    /// (non-zero exit)".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub situation: String,
    /// What to do, e.g. "retry it with `./tool --format=json`".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    /// One-line evidence summary, e.g. "failed then succeeded
    /// in-turn; turn took 13 steps (p50 8)".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// Trajectory pointer into the producing episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<LessonEvidence>,
    /// Contrast evidence kinds (see `CONTRAST_*`); empty for
    /// agent-written/verified lessons and for `candidate` lessons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contrast: Vec<String>,
}

impl LessonStructure {
    /// True when every part is empty (a legacy/unstructured row).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.situation.is_empty()
            && self.action.is_empty()
            && self.why.is_empty()
            && self.evidence.is_none()
            && self.contrast.is_empty()
    }

    /// Whether this lesson carries any contrast evidence kind
    /// (agent-written lessons leave the list empty by design).
    #[must_use]
    pub fn has_contrast(&self) -> bool {
        !self.contrast.is_empty()
    }

    /// Record a contrast kind (idempotent; ignores empties).
    pub fn add_contrast(&mut self, kind: &str) {
        if !kind.is_empty() && !self.contrast.iter().any(|k| k == kind) {
            self.contrast.push(kind.to_owned());
        }
    }
}

/// Compact rendering of a structured lesson:
/// `When <situation>: <action> (<why>)`, each part dropped when
/// empty (no dangling colon/parenthesis). Falls back to the stored
/// text when no structure is present.
#[must_use]
pub fn render_structured(structure: &LessonStructure, fallback_text: &str) -> String {
    if structure.is_empty() {
        return fallback_text.to_owned();
    }
    let mut out = String::new();
    if !structure.situation.is_empty() {
        out.push_str("When ");
        out.push_str(structure.situation.trim());
        out.push_str(": ");
    }
    out.push_str(structure.action.trim());
    if !structure.why.is_empty() {
        out.push_str(" (");
        out.push_str(structure.why.trim());
        out.push(')');
    }
    out.trim().to_owned()
}

/// Split an agent-written `"When …: …"` text into situation/action
/// (T44 item 1). Agent sentences are long and carry `;`-clauses
/// and `(detail)` parentheticals, so the split is *syntactic*,
/// not terminator-based: the situation is the text up to the
/// first comma, and the action is the text after the first
/// `", "` — but only when the remainder holds ONE sentence
/// (exactly one final `.`/`!`/`?` and no `;`). Anything else
/// (multi-sentence agent prose, no comma) leaves the structure
/// empty; the lesson keeps its free text verbatim.
#[must_use]
pub fn parse_when_prefix(text: &str) -> LessonStructure {
    let mut structure = LessonStructure::default();
    let Some(rest) = text.trim_start().strip_prefix("When ") else {
        return structure;
    };
    let Some(comma) = rest.find(", ") else {
        return structure;
    };
    let situation = rest[..comma].trim();
    let action = rest[comma + 2..].trim();
    if situation.is_empty()
        || action.is_empty()
        || situation.len() > 120
        || situation.contains(['.', '!', '?', ';', '(', '='])
        || action.contains(';')
        || action.matches(['.', '!', '?']).count() != 1
        || !action.ends_with(['.', '!', '?'])
    {
        return structure;
    }
    structure.situation = situation.to_owned();
    structure.action = action.trim_end_matches(['.', '!', '?']).to_owned();
    structure
}

/// Role-slot rendering for a task-parameter token (T44 item 2):
/// a 4-digit year → `<year from the task>`; a pure-digits token →
/// `<n from the task>`; everything else names its role from the
/// nearest preceding flag (`--id <id from the task>`), else
/// `<value from the task>`.
#[must_use]
pub fn role_slot(token: &str, flag_hint: Option<&str>) -> String {
    let core = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    // A flag-named value wins over the generic numeric slot: the
    // lesson reads `--id <id from the task>`, naming the ROLE the
    // value fills (T44 item 2's example).
    if let Some(flag) = flag_hint
        && !flag.is_empty()
    {
        return format!("<{flag} from the task>");
    }
    if core.len() == 4 && core.bytes().all(|b| b.is_ascii_digit()) {
        return "<year from the task>".to_owned();
    }
    if !core.is_empty() && core.bytes().all(|b| b.is_ascii_digit()) {
        return "<n from the task>".to_owned();
    }
    "<value from the task>".to_owned()
}

/// Whether `core` (punctuation-stripped) is a task parameter:
/// a digit run, or a token embedded (word-boundary-ish) in
/// `task_prompt`. Deliberately conservative — a token that is
/// merely common English is never a parameter.
fn is_task_parameter(token: &str, task_prompt: &str, path_like: bool) -> bool {
    let core = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    if core.len() >= 2 && core.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if task_prompt.contains(core) {
        return true;
    }
    // Path segment carrying a digit run (shop-2019.html): only
    // inside path/URL/command tokens — bare words never qualify.
    path_like
        && core.len() > 4
        && core
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|seg| seg.len() >= 2 && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a whitespace token is a path/URL/command token worth
/// digit-run slotting: contains `/` or `://`, starts with a flag,
/// or is a backticked filename carrying a digit run. Deliberately
/// narrow — prose (`4213`, `Zweigwerk`) never qualifies.
fn is_path_token(token: &str) -> bool {
    if token.contains('/') || token.contains("://") {
        return true;
    }
    if token.starts_with("--") || token.starts_with("`--") {
        return true;
    }
    token.starts_with('`')
        && token.trim_matches('`').contains('.')
        && token.chars().any(|c| c.is_ascii_digit())
}

/// Rewrite one backticked/path-ish token: every digit run inside a
/// path/URL/command becomes a role slot, the rest is kept. A token
/// with no digit run is returned unchanged.
fn generalise_token(token: &str, flag_hint: Option<&str>) -> String {
    // Split the token into (lead punctuation, core, trail
    // punctuation) so backticks/quotes/parens are preserved and
    // only digit runs inside the CORE become slots. A leading `/`
    // is stripped with the other lead punctuation and re-added
    // only when the core itself is a path (starts with `/`).
    let lead_len = token.len() - token.trim_start_matches(['`', '"', '\'', '(', '[']).len();
    let (lead, rest) = token.split_at(lead_len);
    let trail_len = rest.len()
        - rest
            .trim_end_matches(|c: char| {
                matches!(c, '`' | '"' | '\'' | ')' | ']' | '>' | ',' | ';' | ':')
            })
            .len();
    let (core, trail) = rest.split_at(rest.len() - trail_len);
    // A pure flag (`--format=json`) has no path part worth
    // slotting — only its digit-run VALUES slot (none here).
    let slotted = {
        let mut out = String::with_capacity(core.len());
        let chars: Vec<char> = core.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].is_ascii_digit() {
                let mut j = i;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                let run: String = chars[i..j].iter().collect();
                if run.len() >= 2 {
                    out.push_str(&role_slot(&run, flag_hint));
                    i = j;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    };
    format!("{lead}{slotted}{trail}")
}

/// Generalise task parameters out of a lesson text (T44 item 2):
/// tokens that also appear in `task_prompt` (numbers, years, ids,
/// quoted names) and digit runs inside paths/URLs/commands are
/// replaced by role slots (`shop-<year from the task>.html`,
/// `--id <id from the task>`). Everything else is untouched, so an
/// already-general lesson passes through byte-identical.
#[must_use]
pub fn generalise_lesson_text(text: &str, task_prompt: &str) -> String {
    // Work token-by-token over the ORIGINAL punctuation, but slot
    // whole cores only: path/URL/command tokens get their digit
    // runs slotted in place (keeping backticks/punctuation), flag
    // values get a named role, everything else is untouched.
    let mut out: Vec<String> = Vec::new();
    let mut prev_flag: Option<String> = None;
    for token in text.split_whitespace() {
        let lowered = token.to_ascii_lowercase();
        let path_like = is_path_token(token);
        if path_like {
            out.push(generalise_token(token, prev_flag.as_deref()));
        } else if is_task_parameter(token, task_prompt, false) {
            out.push(role_slot(token, prev_flag.as_deref()));
        } else {
            out.push(token.to_owned());
        }
        if lowered.starts_with("--") {
            prev_flag = Some(
                lowered
                    .trim_start_matches('-')
                    .split(['=', ':'])
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '('))
                    .to_owned(),
            );
        } else if !token.is_empty() && !token.starts_with('-') {
            // A value token consumes the flag hint.
            prev_flag = None;
        }
    }
    out.join(" ")
}

/// Collapse a path segment that differs across writers (T44 item 2,
/// second bullet): `new_path` against an earlier same-scope
/// lesson's path — segments that differ (and look parametric:
/// digits or `{n}`) become `{n}`. Segment counts must match.
#[must_use]
pub fn collapse_path_pattern(new_path: &str, earlier_path: &str) -> String {
    let new_segs: Vec<&str> = new_path.split('/').collect();
    let old_segs: Vec<&str> = earlier_path.split('/').collect();
    if new_segs.len() != old_segs.len() {
        return new_path.to_owned();
    }
    new_segs
        .iter()
        .zip(old_segs.iter())
        .map(|(n, o)| {
            let parametric = |s: &str| s.contains("{n}") || s.chars().any(|c| c.is_ascii_digit());
            if n == o || !(parametric(n) && parametric(o)) {
                (*n).to_owned()
            } else {
                "{n}".to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Recurrence count (T44 item 3c): how many stored lessons in
/// `scope` share `normalized_text`, excluding rows from
/// `exclude_session`. The caller counts the current proposal as
/// the second sighting when this returns ≥1 from another session.
pub fn same_scope_recurrences(
    store: &crate::store::MemoryStore,
    scope: &str,
    normalized_text: &str,
    exclude_session: &str,
) -> Result<usize> {
    let all = store.all_lessons()?;
    Ok(all
        .iter()
        .filter(|l| {
            l.scope_glob == scope
                && normalize_text(&l.text) == normalized_text
                && l.provenance.source_session != exclude_session
        })
        .count())
}

/// Whether `lesson` is an auto-detected candidate for the contrast
/// gate: not agent-written, not verified, not force. Sub-trajectory
/// and verified-outcome rows from the discovered/pair writers are
/// auto; agent-reported rows are exempt (the agent is the evidence).
#[must_use]
pub fn contrast_gated(lesson: &Lesson) -> bool {
    !lesson.force && !lesson.provenance.agent_reported && !lesson.provenance.verified_outcome
}
