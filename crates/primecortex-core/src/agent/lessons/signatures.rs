//! Lesson mistake signatures: normalized error fingerprint -> lesson map.

use primecortex_types::{ContentPart, Message};

use super::super::*;

/// First raw tool-error text in `history` whose normalized form
/// equals `normalized_fingerprint`, with its tool name — the
/// occurrence a lesson signature is built from. `None` when the
/// transcript carries no such error.
pub(in crate::agent) fn first_error_matching(
    history: &[Message],
    normalized_fingerprint: &str,
) -> Option<(String, String)> {
    for message in history {
        for part in &message.content {
            if let ContentPart::ToolResult {
                content,
                name,
                is_error,
                ..
            } = part
                && *is_error
            {
                let raw = tool_content_error_text(content);
                if primecortex_memory::expel::normalize_error_string(&raw) == normalized_fingerprint
                {
                    return Some((raw, name.clone()));
                }
            }
        }
    }
    None
}

/// Mistake signature of one stored lesson in a concrete session
/// context (Opus Runde 6 Q4): `(class, tool_name,
/// error_fingerprint, family_tag)` where the fingerprint is the
/// lesson's stored normalized `error_signature` when present, else
/// the first error in `history` raised by a tool call touching a
/// path that matches the lesson's scope (or any touched path for a
/// global lesson); `tool_name` and the pc12 `class` come from that
/// same error when found (empty = unknown → wildcard on match);
/// `family_tag` is the lesson's `scope_glob` (empty scope =
/// `None`). Returns `None` when no fingerprint can be derived —
/// such a lesson can be eligible for injection/shadow purposes
/// but never for the repeat metric, and the report says so by
/// simply not counting it. (A pc15-eval taxonomy class is NOT
/// derived here: stored transcripts carry no taxonomy — see
/// `MistakeSignature` docs in `session_store`.)
#[must_use]
pub fn lesson_mistake_signature(
    lesson: &primecortex_memory::Lesson,
    cwd: &str,
    touched_paths: &[String],
    history: &[Message],
) -> Option<crate::session_store::MistakeSignature> {
    let family_tag = (!lesson.scope_glob.is_empty()).then(|| lesson.scope_glob.clone());
    let stored = lesson
        .error_signature
        .as_deref()
        .map(primecortex_memory::expel::normalize_error_string)
        .filter(|s| !s.is_empty());
    let (raw, tool_name, class) = match stored {
        Some(fp) => match first_error_matching(history, &fp) {
            Some((raw, tool)) => {
                let class = primecortex_memory::expel::classify_error_string(&raw);
                (raw, tool, class)
            }
            None => (fp, String::new(), String::new()),
        },
        None => {
            // Scope lesson: first error whose tool call touched a
            // path matching this lesson's scope (global lessons
            // match any touched path). Walk calls and results in
            // transcript order, pairing by proximity: a result's
            // error counts when the most recent preceding call
            // touched a matching path.
            let mut last_call_touched = false;
            let mut found: Option<(String, String)> = None;
            'outer: for message in history {
                for part in &message.content {
                    match part {
                        ContentPart::ToolCall { arguments, .. } => {
                            let mut paths = Vec::new();
                            paths_from_json_value(arguments, cwd, &mut paths);
                            last_call_touched = paths.iter().any(|p| {
                                touched_paths.contains(p)
                                    && primecortex_memory::lessons::scope_matches(
                                        &lesson.scope_glob,
                                        p,
                                    )
                            });
                        }
                        ContentPart::ToolResult {
                            content,
                            name,
                            is_error,
                            ..
                        } if *is_error && last_call_touched => {
                            let raw = tool_content_error_text(content);
                            if !raw.trim().is_empty() {
                                found = Some((raw, name.clone()));
                                break 'outer;
                            }
                        }
                        _ => {}
                    }
                }
            }
            let (raw, tool) = found?;
            let class = primecortex_memory::expel::classify_error_string(&raw);
            (raw, tool, class)
        }
    };
    if primecortex_memory::expel::normalize_error_string(&raw).is_empty() {
        return None;
    }
    Some(crate::session_store::MistakeSignature::from_error_parts(
        class, tool_name, &raw, family_tag,
    ))
}

/// Build the lesson-id → mistake-signature map the holdout report
/// loader needs (`SessionStore::holdout_session_inputs`), from
/// everything retrievable in this session context: scope lessons
/// for every touched path (global/`force` inclusions ride along)
/// unioned with error-matching lessons for every error string in
/// the transcript, signatures derived by
/// [`lesson_mistake_signature`]. Lessons with no derivable
/// fingerprint are absent from the map (documented there).
#[must_use]
pub fn build_lesson_signature_map(
    store: &primecortex_memory::MemoryStore,
    cwd: &str,
    touched_paths: &[String],
    history: &[Message],
) -> std::collections::HashMap<String, crate::session_store::MistakeSignature> {
    let mut lessons: Vec<primecortex_memory::Lesson> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_all = |candidates: Vec<primecortex_memory::Lesson>| {
        for lesson in candidates {
            if seen.insert(lesson.id.clone()) {
                lessons.push(lesson);
            }
        }
    };
    for path in touched_paths {
        if let Ok(ranked) = store.lessons_for_scope(path) {
            push_all(ranked);
        }
    }
    for message in history {
        for part in &message.content {
            if let ContentPart::ToolResult {
                content, is_error, ..
            } = part
                && *is_error
            {
                let raw = tool_content_error_text(content);
                if !raw.trim().is_empty()
                    && let Ok(ranked) = store.lessons_for_error(&raw)
                {
                    push_all(ranked);
                }
            }
        }
    }
    let mut map = std::collections::HashMap::new();
    for lesson in &lessons {
        if let Some(sig) = lesson_mistake_signature(lesson, cwd, touched_paths, history) {
            map.insert(lesson.id.clone(), sig);
        }
    }
    map
}

/// Error text carried by a tool-result/output JSON payload: a bare
/// string, or the `error` field of an object; anything else renders
/// as compact JSON so classification still sees the wording.
pub(crate) fn tool_content_error_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => map
            .get("error")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| content.to_string()),
        other => other.to_string(),
    }
}
