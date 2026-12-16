//! After-turn learning helpers: ExpeL pool pairing, costly-success p50
//! inputs and distilled-lesson writing.

use primecortex_types::Message;

use super::*;

/// Compact task slug for the ExpeL pool tag (`expel:<task>`):
/// goal/title text when a user message carries one (a `Goal:` /
/// `Title:` prefixed user message — the only goal channel this loop
/// has; `ToolContext` carries no session title), otherwise the cwd
/// basename + the first user message, alnum tokens joined by `-`,
/// capped at 60 chars. Deterministic; `"turn"` when nothing usable
/// remains. Success/failure pairs for the same task in the same
/// repo/session share a slug and can be compared into one insight —
/// the cwd component keeps different repos' openers from colliding.
pub(super) fn expel_task_slug(history: &[Message], cwd: &str) -> String {
    fn slug_tokens(text: &str, out: &mut String) {
        for tok in text.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
            if tok.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('-');
            }
            out.push_str(tok);
            if out.chars().count() >= 60 {
                break;
            }
        }
    }
    // Explicit goal/title first (case-insensitive `Goal:`/`Title:`).
    let goal = history
        .iter()
        .filter(|m| m.role == Role::User)
        .find_map(|m| {
            let text = m.plain_text();
            let trimmed = text.trim_start();
            for prefix in ["goal:", "title:"] {
                if trimmed
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                {
                    // SAFETY-UTF8: the `get` above proved the first
                    // `prefix.len()` bytes end on a boundary.
                    #[allow(clippy::string_slice)]
                    return Some(trimmed[prefix.len()..].to_owned());
                }
            }
            None
        });
    let mut slug = String::new();
    if let Some(goal_text) = goal {
        slug_tokens(&goal_text, &mut slug);
    } else {
        let base = std::path::Path::new(cwd)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        slug_tokens(&base, &mut slug);
        let first_user = history
            .iter()
            .find(|m| m.role == Role::User)
            .map(Message::plain_text)
            .unwrap_or_default();
        slug_tokens(&first_user, &mut slug);
    }
    let slug: String = slug.chars().take(60).collect();
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "turn".to_owned()
    } else {
        slug
    }
}

/// Compact pool summary for one finished turn: outcome label +
/// the last assistant text (whitespace-collapsed, char-capped),
/// falling back to the bare outcome label. Deterministic — no
/// provider call, so a fake/scripted provider reply can never
/// become pool material beyond what the turn actually produced.
pub(super) fn expel_turn_summary(history: &[Message], label: &str) -> String {
    let last_assistant = history
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(Message::plain_text)
        .unwrap_or_default();
    let collapsed: String = last_assistant
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let text: String = collapsed.chars().take(300).collect();
    if text.is_empty() {
        format!("turn outcome: {label}")
    } else {
        format!("{label}: {text}")
    }
}

/// Effective costly-success p50 for one turn (Opus Runde 3 —
/// p50 freeze): a configured override
/// ([`AgentConfig::costly_success_p50_override`]) WINS over both a
/// history-derived value already on the signal and the history scan
/// the caller would otherwise run — when set, the (self-referential)
/// historical median is ignored entirely. Without an override the
/// current value (history when the caller computed it, else the
/// absolute fallback downstream) stands unchanged.
pub(super) fn resolve_costly_p50(
    override_p50: Option<usize>,
    current_p50: Option<usize>,
) -> Option<usize> {
    override_p50.or(current_p50)
}

/// Historical task-class step median (p50) for the costly-success
/// trigger (pc12 (a)), derived from the session store with its
/// EXISTING api (`list` + `load` — no store schema change): for
/// each persisted session (newest first, capped scan) whose task
/// slug matches this turn's slug (same [`expel_task_slug`] rule),
/// the sample is its assistant-message count — the persisted
/// proxy for model rounds. Honest limits: final per-turn steps are
/// not persisted anywhere, so a multi-turn session contributes its
/// whole-transcript round count, not one episode's steps; the
/// current session is excluded (the sink may already have saved
/// this turn). Returns `None` (→ absolute fallback) when fewer
/// than [`crate::reflect::COSTLY_SUCCESS_MIN_HISTORY_SAMPLES`]
/// matching sessions exist or the store is unavailable.
pub(super) fn historical_task_p50_steps(
    store: Option<&crate::session_store::SessionStore>,
    current_session_id: &str,
    history: &[Message],
    cwd: &str,
) -> Option<usize> {
    const HISTORY_SCAN_LIMIT: usize = 50;
    let store = store?;
    let slug = expel_task_slug(history, cwd);
    let sessions = store.list().ok()?;
    let mut samples = Vec::new();
    for session in sessions.iter().take(HISTORY_SCAN_LIMIT) {
        if session.id.to_string() == current_session_id {
            continue;
        }
        let Ok((_, persisted)) = store.load(session.id) else {
            continue;
        };
        if expel_task_slug(&persisted, &session.cwd) != slug {
            continue;
        }
        let rounds = persisted
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        if rounds > 0 {
            samples.push(rounds);
        }
    }
    crate::reflect::task_p50_steps(&samples)
}

/// Paths mentioned in free text (prompt), normalized against `cwd`
/// via the memory crate's heuristic ([`primecortex_memory::expel::normalize_touched_path`]).
/// Whitespace tokens only — prose over-matching is bounded by the
/// path-like filter there.
pub(super) fn paths_mentioned_in_text(text: &str, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in text.split_whitespace() {
        let normalized = primecortex_memory::expel::normalize_touched_path(token, cwd);
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

/// Path-like string values anywhere in a tool-call arguments JSON,
/// normalized against `cwd` and deduplicated (first-seen order).
pub(super) fn paths_from_json_value(value: &serde_json::Value, cwd: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            let normalized = primecortex_memory::expel::normalize_touched_path(s, cwd);
            if !normalized.is_empty() && !out.contains(&normalized) {
                out.push(normalized);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                paths_from_json_value(item, cwd, out);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                paths_from_json_value(item, cwd, out);
            }
        }
        _ => {}
    }
}

/// The success/failure pool pair for `task`, when both sides exist
/// (Wave 4: shared by the template-insight writer and the pair-
/// distillation wiring in `agent::outcome`).
pub(super) fn expel_pair_entries(
    store: &primecortex_memory::MemoryStore,
    task: &str,
) -> Option<(
    primecortex_types::MemoryEntry,
    primecortex_types::MemoryEntry,
)> {
    let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![format!("expel:{task}")];
    let hits = store.recall_scored(&query, 100).ok()?;
    let success = hits.iter().find(|h| {
        h.entry
            .tags
            .iter()
            .any(|t| t == primecortex_memory::expel::POOL_SUCCESS_TAG)
    })?;
    let failure = hits.iter().find(|h| {
        h.entry
            .tags
            .iter()
            .any(|t| t == primecortex_memory::expel::POOL_FAILURE_TAG)
    })?;
    Some((success.entry.clone(), failure.entry.clone()))
}

/// When the pool for `task` holds both a success and a failure
/// entry, persist ONE deterministic insight via
/// `apply_insight_op(Add)` — unless an identical insight already
/// exists in the store (dedup by normalized text). Best effort:
/// every error is swallowed (learning, not control flow); no
/// provider call happens on this path.
///
/// Wave 4 template gate: the deterministic template text must pass
/// [`primecortex_memory::lessons::check_lesson_specificity`] or the
/// `Add` is skipped (debug-logged) — template paths never create
/// injectable content; injectable lessons come from pair
/// distillation (`agent::lessons::distill`) instead.
pub(super) fn maybe_add_expel_insight(store: &primecortex_memory::MemoryStore, task: &str) {
    let Some((success, failure)) = expel_pair_entries(store, task) else {
        return;
    };
    let clip = |s: &str| -> String { s.chars().take(200).collect() };
    let text = format!(
        "Insight for {task}: the successful run ({}) differed from the failed run ({}); \
         prefer the successful move and avoid the failed one.",
        clip(&success.text),
        clip(&failure.text)
    );
    let verdict = primecortex_memory::lessons::check_lesson_specificity(&text, "", None);
    if !verdict.passed {
        eprintln!(
            "primecortex: DEBUG expel template insight skipped for {task} \
             (specificity: {})",
            verdict.reason
        );
        return;
    }
    let norm = primecortex_memory::normalize_text(&text);
    if let Ok(existing) = store.recall(&text, 10)
        && existing.iter().any(|e| {
            e.kind == primecortex_types::MemoryKind::Insight
                && primecortex_memory::normalize_text(&e.text) == norm
        })
    {
        return; // identical insight already persisted — dedup over the store
    }
    if let Ok(Some(insight_id)) = primecortex_memory::apply_insight_op(
        store,
        None,
        primecortex_memory::InsightOp::Add { text },
    ) {
        // State propagation: the insight inherits the pair's `sig-…`
        // tags (union) so state retrieval at turn start / on-error
        // can surface the distilled lesson itself, not only the raw
        // pool trajectories. Slug tags are NOT copied — the insight
        // stays slug-free, retrievable by state (and by its text).
        if let Ok(Some(mut entry)) = store.get(&insight_id) {
            let mut tags = entry.tags.clone();
            for tag in success.tags.iter().chain(failure.tags.iter()) {
                if tag.to_lowercase().starts_with("sig-")
                    && !tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
                {
                    tags.push(tag.clone());
                }
            }
            if tags.len() != entry.tags.len() {
                entry.tags = tags;
                let _ = store.upsert(&entry);
            }
        }
    }
}

/// Mutating-touch paths of the turn slice (from the last user
/// message on): target paths of edit/write tool calls, PLUS
/// path-like tokens of shell-like calls' `command` strings
/// (LEARN-12 — a shell-mediated edit of a test/verifier file is an
/// instrument edit exactly like an fs.edit, and the write gate
/// must see it). Pure reads never count as episode "diff".
pub(super) fn episode_mutating_touched_paths(history: &[Message], cwd: &str) -> Vec<String> {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let mut out: Vec<String> = Vec::new();
    let push = |path: String, out: &mut Vec<String>| {
        if !path.is_empty() && !out.contains(&path) {
            out.push(path);
        }
    };
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolCall {
                name, arguments, ..
            } = part
            {
                if is_mutating_tool_name(name) {
                    for path in lesson_target_paths(arguments, cwd) {
                        push(path, &mut out);
                    }
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                let shell_like =
                    lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.");
                if !shell_like {
                    continue;
                }
                // Shell-mediated edits: every path-like token of the
                // command string (sed/python/redirection targets),
                // tokenised with the prompt-path heuristic, plus any
                // explicit path arguments the shell tool carries.
                fn command_strings(value: &serde_json::Value, out: &mut Vec<String>) {
                    match value {
                        serde_json::Value::Object(map) => {
                            for (key, item) in map {
                                if (key == "command" || key == "cmd")
                                    && let Some(s) = item.as_str()
                                {
                                    out.push(s.to_owned());
                                }
                                command_strings(item, out);
                            }
                        }
                        serde_json::Value::Array(items) => {
                            for item in items {
                                command_strings(item, out);
                            }
                        }
                        _ => {}
                    }
                }
                let mut commands = Vec::new();
                command_strings(arguments, &mut commands);
                for command in &commands {
                    for path in paths_mentioned_in_text(command, cwd) {
                        push(path, &mut out);
                    }
                }
                for path in lesson_target_paths(arguments, cwd) {
                    push(path, &mut out);
                }
            }
        }
    }
    out
}

/// Test/verifier touch heuristic for the write gate (pc16, Opus
/// Runde 3): a path counts when a segment is `tests`/`test`/
/// `__tests__`, the file name looks like a test file
/// (`test_*`, `*_test.*`, `*_tests.rs`, `conftest.py`), it is a
/// verifier config (`clippy.toml`, `rustfmt.toml`, `deny.toml`,
/// `pytest.ini`, `setup.cfg`, `tox.ini` incl. dotfile spellings),
/// or it lives under `.github/workflows/`. Heuristic by design —
/// documented, deliberately small.
pub(super) fn path_is_test_or_verifier(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    if lower.contains(".github/workflows/") {
        return true;
    }
    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if segments
        .iter()
        .any(|s| matches!(*s, "tests" | "test" | "__tests__"))
    {
        return true;
    }
    let file = segments.last().copied().unwrap_or_default();
    file.starts_with("test_")
        || file.contains("_test.")
        || file.contains("_tests.rs")
        || file == "conftest.py"
        || matches!(
            file,
            "clippy.toml"
                | ".clippy.toml"
                | "rustfmt.toml"
                | ".rustfmt.toml"
                | "deny.toml"
                | "pytest.ini"
                | "setup.cfg"
                | "tox.ini"
        )
}

/// Narrow explicit-demand override for the write gate: the turn's
/// opening user message mentions tests together with a
/// write-direction verb. Fragile heuristic (documented) — it exists
/// so an explicitly test-writing task is not blocked wholesale; a
/// task-level flag would be the honest channel and does not exist.
pub(super) fn prompt_explicitly_requests_tests(history: &[Message]) -> bool {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let first_user = history[start..]
        .iter()
        .find(|m| m.role == Role::User)
        .map(Message::plain_text)
        .unwrap_or_default()
        .to_ascii_lowercase();
    first_user.contains("test")
        && [
            "write",
            "add",
            "create",
            "edit",
            "update",
            "schreibe",
            "erstelle",
            "bearbeite",
            "ergänze",
            "füge",
        ]
        .iter()
        .any(|verb| first_user.contains(verb))
}

/// Scope glob for a distilled lesson, derived from the episode's
/// touched paths (pc16): the parent directory of the first
/// path-like touch plus `/**` (`crates/foo/bar.rs` →
/// `crates/foo/**`); a lone top-level file yields its extension glob
/// (`*.txt`); no path-like touch yields the global scope (`""`).
pub(super) fn lesson_scope_from_touched(paths: &[String]) -> String {
    for path in paths {
        let replaced = path.replace('\\', "/");
        let segments: Vec<&str> = replaced.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 {
            return format!("{}/**", segments[..segments.len() - 1].join("/"));
        }
        if segments.len() == 1
            && let Some((_, ext)) = segments[0].rsplit_once('.')
            && !ext.is_empty()
        {
            return format!("*.{ext}");
        }
    }
    String::new()
}

/// Distil one costly-success reflection into the lesson store (pc16
/// write path, Opus Q6.7 + Runde 3): only a VERIFIED episode reaches
/// here (the costly-success gate is the caller-side double gate;
/// the store's `upsert_lesson` provenance gate is the third), and an
/// episode whose MUTATING calls touched test files or verifier
/// config writes NOTHING (it edited the measuring instrument, so
/// its "verified" outcome proves nothing — unless the prompt
/// explicitly demanded test work, narrow heuristic above).
/// Provenance: `trace_ref = source_session = session_id`; scope from
/// the episode's touched paths ([`lesson_scope_from_touched`]);
/// trigger `first_touch`. Dedup: an identical normalized text already
/// stored for the probe path is not rewritten (fresh id per write
/// otherwise). Best effort: every failure is swallowed (learning,
/// never control flow).
pub(super) fn write_distilled_lesson(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    session_id: &str,
    cwd: &str,
    history: &[Message],
    signal: &crate::reflect::TurnSignal,
    text: &str,
) {
    // Frozen/off arms refuse every lesson write (Opus Runde 3):
    // a test run against a frozen store must not write back into
    // the snapshot it reads, and the off arm behaves like an
    // empty store (which could not accept the write either — the
    // refusal is here, before any store access, not a silent
    // upsert-into-nowhere).
    if !lesson_store_mode.allows_writes() {
        return;
    }
    if !signal.verified_success() {
        return;
    }
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let spec = primecortex_memory::lessons::check_lesson_specificity(text, "", None);
    if !spec.passed && spec.reason.starts_with("boilerplate_phrase:") {
        return;
    }
    let mutating = episode_mutating_touched_paths(history, cwd);
    if mutating.iter().any(|p| path_is_test_or_verifier(p))
        && !prompt_explicitly_requests_tests(history)
    {
        return;
    }
    let touched = state_signature_for_turn(history, cwd, signal).touched_paths;
    let scope_glob = lesson_scope_from_touched(&touched);
    let Some(store) = profile_store else {
        return;
    };
    let Ok(guard) = store.lock() else {
        return;
    };
    let probe = touched
        .first()
        .cloned()
        .unwrap_or_else(|| "lesson-probe.rs".to_owned());
    let normalized_new = primecortex_memory::normalize_text(text);
    if let Ok(existing) = guard.lessons_for_scope(&probe)
        && existing
            .iter()
            .any(|l| primecortex_memory::normalize_text(&l.text) == normalized_new)
    {
        return; // identical lesson already stored for this scope — dedup
    }
    let now = chrono::Utc::now().timestamp();
    let mut lesson = primecortex_memory::Lesson::new(
        text.to_owned(),
        primecortex_memory::LessonProvenance::verified(
            session_id.to_owned(),
            session_id.to_owned(),
            now,
        ),
    );
    lesson.scope_glob = scope_glob;
    lesson.trigger = primecortex_memory::LessonTrigger::FirstTouch;
    // T44: structure + contrast for costly-success distillations —
    // the episode IS contrast (a costly success above p50).
    let mut structure = primecortex_memory::parse_when_prefix(text);
    if structure.is_empty() {
        structure.situation = "this task succeeds at high cost".to_owned();
        structure.action = text.to_owned();
    }
    structure.why = format!(
        "costly success ({} steps, p50 {})",
        signal.steps,
        signal.task_p50_steps.unwrap_or(0)
    );
    structure.add_contrast(primecortex_memory::CONTRAST_COSTLY_SHORTCUT);
    lesson.structure = structure;
    lesson.text = primecortex_memory::render_structured(&lesson.structure, text);
    let _ = guard.upsert_lesson(&lesson);
}
