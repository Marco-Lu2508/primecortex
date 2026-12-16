//! Near-duplicate lesson merging (T52 item 4): per scope, a new
//! lesson whose NORMALISED ACTION equals an existing lesson's
//! action merges into it instead of cloning. Normalised action
//! = the structured `action` (or the text after the last `:`
//! for unstructured rows), slotted (numbers/years/ids), with the
//! why/evidence tail ignored, and incidental list items dropped
//! (common subsequence of backticked items + final command).
//!
//! Merge records the new session (recurrence contrast, first
//! session kept as provenance) and unions the evidence pointer.

use crate::lessons::Lesson;
use crate::rank::normalize_text;

/// Normalised action key for merge equality: the structured
/// action when present, else the text after the first `": "`
/// (situation dropped). Slotted + whitespace-collapsed.
#[must_use]
pub fn normalised_action_key(lesson: &Lesson) -> String {
    let raw = if !lesson.structure.action.trim().is_empty() {
        lesson.structure.action.clone()
    } else {
        // SAFETY-UTF8: `find(": ")` returns a byte index at an
        // ASCII boundary; `i + 2` is after the ASCII ": " pair.
        #[allow(clippy::string_slice)]
        let after = match lesson.text.find(": ") {
            Some(i) => lesson.text[i + 2..].to_owned(),
            None => lesson.text.clone(),
        };
        after
    };
    normalised_action_key_for_text(&raw)
}

/// Normalised action key for a bare action string (the in-pool
/// duplicate scan's probe form).
#[must_use]
pub fn normalised_action_key_for_text(raw: &str) -> String {
    let generalised = crate::lesson_generalise::generalise_lesson_text(raw, "");
    // Common-subsequence normalisation for list actions: keep
    // backticked items that are paths/commands, drop incidental
    // file listings beyond the final command.
    let items: Vec<String> = crate::lesson_hygiene::backticked_items(&generalised)
        .into_iter()
        .map(|s| normalize_text(&s))
        .filter(|s| !s.is_empty())
        .collect();
    if items.len() >= 3 {
        // Keep first + last (the final command is the action's
        // point; middle files are incidental per-session reads).
        let first = items[0].clone();
        let last = items[items.len() - 1].clone();
        return format!("{first} .. {last}");
    }
    normalize_text(&generalised)
}

/// Whether two lessons are near-duplicates by normalised action
/// (same scope assumed by caller).
#[must_use]
pub fn actions_near_equal(a: &Lesson, b: &Lesson) -> bool {
    normalised_action_key(a) == normalised_action_key(b)
}

/// Find a stored lesson in `scope_glob` whose normalised action
/// equals `incoming`'s (T52 near-duplicate merge target).
/// Uses the scope-exact index candidates (T52: never decode
/// unrelated rows — the corrupt-row isolation invariant).
pub fn find_action_duplicate(
    store: &crate::store::MemoryStore,
    incoming: &Lesson,
    scope_glob: &str,
) -> primecortex_types::Result<Option<String>> {
    let candidates = crate::lessons_index::fetch_scope_exact_candidates(store, scope_glob)?;
    let pool = match candidates {
        Some(c) => c,
        None => store.all_lessons()?,
    };
    Ok(find_action_duplicate_in(&pool, &incoming.text, scope_glob)
        .or_else(|| find_action_duplicate_in(&pool, &incoming.structure.action, scope_glob)))
}

/// In-pool variant over already-fetched candidates (the
/// anti-junk path passes its indexed pool here — no second scan).
#[must_use]
pub fn find_action_duplicate_in(
    pool: &[Lesson],
    incoming_text: &str,
    scope_glob: &str,
) -> Option<String> {
    let key = normalised_action_key_for_text(incoming_text);
    if key.is_empty() {
        return None;
    }
    pool.iter()
        .find(|l| {
            l.scope_glob == scope_glob
                && (normalised_action_key(l) == key
                    || normalised_action_key_for_text(&l.text) == key)
        })
        .map(|l| l.id.clone())
}
