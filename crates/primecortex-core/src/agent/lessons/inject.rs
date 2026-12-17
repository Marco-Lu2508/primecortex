//! Scoped lesson injection: eligibility, rendering and attribution helpers.

use primecortex_types::Message;

use super::super::*;

/// Hard cap for ONE scoped-lesson injection event's rendered block,
/// in Unicode scalar characters (pc16, Opus Q6.5: ≤400 chars per
/// injection): one first-touch / on-failure / turn-start event renders
/// at most this many chars (header included), top-k lessons by store
/// ranking, lines truncated to fit. Wave 4: lessons draw from the
/// dedicated lesson budget ([`LESSON_INJECTION_TURN_BUDGET_CHARS`]),
/// counted separately from [`MAX_LEARNED_CONTEXT_CHARS`] inside
/// [`append_lesson_injections`], so profile preferences cannot starve
/// lessons out of the shared pool.
pub const LESSON_INJECTION_MAX_CHARS: usize = 400;

/// Max lessons rendered per turn (T35 item 4: up to 3 per turn
/// within the existing 400-char block / 1,200-char turn budgets;
/// was 1 per scope event in Wave 4). In an on-failure event a
/// second lesson may render only when the first matched the
/// exact error-signature tier ([`LESSON_INJECTION_TOP_K_ERROR_EXACT`]).
pub const LESSON_INJECTION_TOP_K: usize = 3;

/// Second-lesson allowance for on-failure events whose first admitted
/// lesson matched the exact error-signature tier (Wave 4 dose rule).
pub const LESSON_INJECTION_TOP_K_ERROR_EXACT: usize = 3;

/// Dedicated per-turn lesson budget in rendered chars (Wave 4):
/// total lesson lines rendered per turn across all injection events,
/// counted separately from [`MAX_LEARNED_CONTEXT_CHARS`] so lessons
/// render even when profile preferences fill the shared pool.
/// Budget-dropped lessons log `included = false` (`store:budget`)
/// exactly as under the shared plan. Per-lesson/event block cap
/// stays [`LESSON_INJECTION_MAX_CHARS`] (400 ≤ R3B's 600).
pub const LESSON_INJECTION_TURN_BUDGET_CHARS: usize = 1_200;

/// Cap on shadow/stale log rows kept per injection event (Wave 4:
/// dose limits apply to *rendered* lessons; shadow/stale rows are
/// evidence logging, not rendering, and keep the pc16 log width).
pub(in crate::agent) const LESSON_SHADOW_LOG_CAP: usize = 3;

/// Header of the scoped-lesson block appended at the TAIL of the
/// dynamic user suffix (pc16: lessons never enter the stable system
/// prompt/prefix — cache discipline, Opus Runde 3).
pub(in crate::agent) const LESSON_SCOPE_HEADER: &str = "\n\n## Lessons (scoped)\nWhen recent episodes contradict an older lesson, the recent evidence wins; older lessons are hints, not rules.\n";
/// Header of the on-failure lesson block (tail of the dynamic suffix,
/// see [`LESSON_SCOPE_HEADER`]).
pub(in crate::agent) const LESSON_ERROR_HEADER: &str = "\n\n## Lessons for this error\nWhen recent episodes contradict an older lesson, the recent evidence wins.\n";

/// Per-turn injection-plan row as logged by `log_turn_injections`:
/// (kind, item_id, chars, provenance, included). Lessons append rows
/// mid-turn; the rows repeat per subsequent provider call exactly
/// like the turn-start candidates (pc12 log semantics).
pub(in crate::agent) type InjectionPlanRow = (String, String, i64, String, bool);

/// One lesson actually rendered into the dynamic suffix this turn
/// (pc16 attribution input). `sent_at_call` is the tool-call-log
/// length at the first provider call that carried the lesson (set at
/// dispatch time in the loop): only tool calls logged AFTER that
/// index can count as followed, so calls the model had already made
/// before seeing the lesson never earn it credit (causal ordering).
/// `exclude` holds lowercased trigger-context tokens (triggering
/// path, its segments/file name, scope-glob segments) that the
/// followed proxy must ignore — see [`lesson_followed`].
#[derive(Debug, Clone)]
pub(in crate::agent) struct RenderedLesson {
    pub(in crate::agent) id: String,
    pub(in crate::agent) text: String,
    /// Structured action tokens source (T44): the lesson's
    /// `structure.action` when present, else empty (followed
    /// detection then reads `text`, as before).
    pub(in crate::agent) action: String,
    pub(in crate::agent) exclude: Vec<String>,
    pub(in crate::agent) sent_at_call: Option<usize>,
}

/// Per-turn lesson-injection state (pc16): which scope globs already
/// got their one injection event this turn, which lessons rendered
/// (attribution), and which normalized error signatures already
/// fired an on-failure injection (≤1× per (signature, turn)).
#[derive(Debug, Default)]
pub(in crate::agent) struct LessonTurnState {
    /// Scope seq snapshot at turn start (T58 age labels).
    pub(in crate::agent) current_seq: Option<i64>,
    pub(in crate::agent) served_scope_globs: std::collections::HashSet<String>,
    pub(in crate::agent) rendered: Vec<RenderedLesson>,
    pub(in crate::agent) served_error_signatures: std::collections::HashSet<String>,
    /// Rendered (or holdout would-be-rendered) lesson chars this turn,
    /// charged against [`LESSON_INJECTION_TURN_BUDGET_CHARS`]
    /// (Wave 4 dedicated budget; header chars of a rendered block are
    /// charged with its first line).
    pub(in crate::agent) rendered_chars: usize,
}

/// Deterministic probation gate (pc16, Opus Q6.7): a probation lesson
/// is eligible for injection in this session iff a stable hash of
/// `(session_id, lesson_id)` admits it — p = ½ across (session,
/// lesson) pairs, and the SAME pair always gets the SAME decision
/// (within a session a lesson is consistently in or out, which is
/// what makes the cross-session A/B attribution meaningful).
///
/// Hash: FNV-1a 64 over `session_id`, a 0xFF separator and
/// `lesson_id`; admitted iff the hash is even. Deliberately NOT
/// `RandomState`/SipHash-with-random-keys: the decision must be
/// reproducible across processes and runs (tests pin it).
///
/// Known fragility (documented): the pc15 lesson model has no
/// lineage id, so the gate keys on `lesson_id`. Editing a lesson's
/// text under the SAME id keeps its probation decision (and, by
/// store design, its counters); the agent's own write path always
/// mints a fresh id per new text, so agent-written content changes
/// start fresh stats under a fresh decision. Stats-reset on
/// same-id content change is not offered by the store API
/// (`upsert_lesson` preserves counters on replace) — open boundary.
pub(in crate::agent) fn lesson_probation_admitted(session_id: &str, lesson_id: &str) -> bool {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for byte in session_id.bytes() {
        mix(byte);
    }
    mix(0xff);
    for byte in lesson_id.bytes() {
        mix(byte);
    }
    hash.is_multiple_of(2)
}

/// Whether a mutating tool name counts as a path-touching writer for
/// lesson purposes (fs.edit/fs.write & friends; shell edits stay
/// invisible to the lesson gates — documented boundary).
pub(in crate::agent) fn is_mutating_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("edit") || lower.contains("write")
}

/// Argument keys that name a call's target path(s) for first-touch
/// lesson retrieval (Read/Edit/Grep-style `path` arguments; values
/// are normalized with the expel path heuristic before matching).
const LESSON_TARGET_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "filePath",
    "target_path",
    "target",
    "dir",
    "directory",
];

/// Target paths of one tool call: string values under
/// [`LESSON_TARGET_KEYS`] anywhere in the arguments JSON, normalized
/// against `cwd` (path-like only), deduplicated in first-seen order.
pub(in crate::agent) fn lesson_target_paths(
    arguments: &serde_json::Value,
    cwd: &str,
) -> Vec<String> {
    fn walk(value: &serde_json::Value, cwd: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    if LESSON_TARGET_KEYS.contains(&key.as_str()) {
                        let mut values: Vec<&str> = Vec::new();
                        match item {
                            serde_json::Value::String(s) => values.push(s),
                            serde_json::Value::Array(items) => {
                                for it in items {
                                    if let serde_json::Value::String(s) = it {
                                        values.push(s);
                                    }
                                }
                            }
                            _ => {}
                        }
                        for raw in values {
                            let normalized =
                                primecortex_memory::expel::normalize_touched_path(raw, cwd);
                            if !normalized.is_empty() && !out.contains(&normalized) {
                                out.push(normalized);
                            }
                        }
                    }
                    walk(item, cwd, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, cwd, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(arguments, cwd, &mut out);
    out
}

/// Lowercased trigger-context tokens a followed-proxy must ignore:
/// the whole primary string, its file name and every path segment,
/// plus every literal segment of the lesson's scope glob. Without
/// this exclusion the proxy is tautological (retrieval by scope path
/// ⇒ "next call touches scope path" is ~always true, Opus Runde 3).
pub(in crate::agent) fn lesson_exclude_tokens(primary: &str, scope_glob: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |tok: &str| {
        let tok = tok.trim().to_ascii_lowercase();
        if !tok.is_empty() && !out.contains(&tok) {
            out.push(tok);
        }
    };
    let normalized = primary.replace('\\', "/");
    push(&normalized);
    for segment in normalized.split('/') {
        push(segment);
    }
    let glob = scope_glob.replace('\\', "/");
    for segment in glob.split(['/', '*']) {
        push(segment);
    }
    out
}

/// Whether an assembled reflection `block` rendered in full inside
/// `dynamic` (LEARN-7): assemble truncates tail blocks at the cap,
/// so a decided-included reflection may be partially (or not at
/// all) present — its injection-plan row must say what rendered.
pub(in crate::agent) fn reflection_fully_rendered(dynamic: &str, block: &str) -> bool {
    !block.is_empty() && dynamic.contains(block)
}

/// Strip a partially rendered `block` tail from `dynamic`
/// (LEARN-7): removes the longest prefix of `block` that forms a
/// suffix of `dynamic`, so reflection rendering is all-or-nothing
/// and the plan row (`included = false`, `store:budget`) matches
/// what the provider actually saw.
pub(in crate::agent) fn strip_partial_block_suffix(dynamic: &mut String, block: &str) {
    if block.is_empty() || dynamic.is_empty() {
        return;
    }
    if let Some(rest) = dynamic.strip_suffix(block) {
        let keep = rest.len();
        dynamic.truncate(keep);
        return;
    }
    let mut keep = dynamic.len();
    for (idx, _) in block.char_indices() {
        if idx == 0 {
            continue;
        }
        // SAFETY-UTF8: `idx` comes from `char_indices` on `block` itself.
        #[allow(clippy::string_slice)]
        let prefix = &block[..idx];
        if dynamic.ends_with(prefix) {
            keep = dynamic.len() - prefix.len();
        }
    }
    dynamic.truncate(keep);
}

/// Staleness gate (pc16, Opus Runde 3; LEARN-2 trigger-aware): true
/// when the path literally referenced by the lesson's scope glob no
/// longer exists under `cwd` AND the current triggering path does
/// not itself match the scope. The referenced path is the glob's
/// literal prefix before the first wildcard (`crates/foo/**` →
/// `crates/foo`, an exact file glob → the file); a global scope
/// (`""`, `"**"`, `"*.rs"`) references no concrete path and is never
/// stale.
///
/// LEARN-2: a scope that matches the triggering path (prompt-named
/// target or first-touch path) is by definition not stale for that
/// touch — in a fresh workspace the target is precisely what the
/// task is about to create, so its parent/`output/` dir routinely
/// does not exist yet. Staleness therefore means "the scope does
/// not match this touch AND its existing files have gone away",
/// not "the not-yet-created target doesn't exist". Without a
/// triggering path (on-failure injection) the plain existence rule
/// stands. Callers skip this check for `force` lessons (pc25).
pub(in crate::agent) fn lesson_scope_is_stale_for_trigger(
    scope_glob: &str,
    cwd: &str,
    trigger: Option<&str>,
) -> bool {
    if let Some(trigger) = trigger
        && primecortex_memory::lessons::scope_matches(scope_glob, trigger)
    {
        return false;
    }
    lesson_scope_is_stale(scope_glob, cwd)
}

/// [`lesson_scope_is_stale_for_trigger`] without a triggering path:
/// the plain literal-prefix existence rule (on-failure injection
/// and other path-less checks).
pub(in crate::agent) fn lesson_scope_is_stale(scope_glob: &str, cwd: &str) -> bool {
    let glob = scope_glob.trim().replace('\\', "/");
    if glob.is_empty() {
        return false;
    }
    let prefix = glob
        .split(['*', '?'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    if prefix.is_empty() {
        return false;
    }
    !std::path::Path::new(cwd).join(prefix).exists()
}

/// Concrete symbol/path keys of a lesson text for the followed proxy
/// (pc16, Opus Runde 3 — strict action predicate): lowercased tokens
/// that name a concrete identifier — containing `_`, `/` or `.`, or
/// camelCase — length ≥ 4, minus trigger-context exclusions
/// ([`lesson_exclude_tokens`]) and pure numbers. Generic prose words
/// never become keys: a lesson without any concrete symbol/path key
/// has NO action predicate and can earn no followed credit (see
/// [`lesson_followed`]). Path-token segments (file names) are added
/// as keys so a later call touching the same file under a different
/// prefix still matches the concrete reference.
pub(in crate::agent) fn lesson_action_keys(text: &str, exclude: &[String]) -> Vec<String> {
    fn is_camel(tok: &str) -> bool {
        tok.len() >= 6
            && tok.chars().any(|c| c.is_uppercase())
            && tok.chars().any(|c| c.is_lowercase())
            && tok.chars().all(|c| c.is_alphanumeric() || c == '_')
    }
    fn qualifies(tok: &str) -> bool {
        tok.len() >= 4
            && !tok.chars().all(|c| c.is_ascii_digit())
            && (tok.contains('_') || tok.contains('/') || tok.contains('.') || is_camel(tok))
    }
    let mut out: Vec<String> = Vec::new();
    let mut push = |tok: &str| {
        let tok = tok.to_ascii_lowercase();
        if qualifies(&tok) && !exclude.contains(&tok) && !out.contains(&tok) {
            out.push(tok);
        }
    };
    for raw in
        text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '/' || c == '-'))
    {
        let tok = raw
            .trim_matches(|c| c == '.' || c == '/' || c == '-')
            .to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        push(&tok);
        if tok.contains('/') {
            for segment in tok.split('/') {
                push(segment);
            }
        }
    }
    out
}

/// Followed proxy (pc16, Opus Runde 3): true iff some LATER tool
/// call's arguments (the model-visible action channel we have — call
/// names are deliberately excluded so `fs.read` in every call can
/// never self-satisfy the proxy) mention one of the lesson's concrete
/// action keys ([`lesson_action_keys`]), trigger-context tokens
/// excluded. Honest limits: lexical only — a model can follow a
/// lesson's guidance without naming its symbols (proxy false
/// negative, no credit), and can name a symbol for unrelated reasons
/// (false positive). Lessons with NO concrete key are never followed
/// under this proxy (no credit for path-touching alone). The shadow
/// (probation-withheld) arm's followed rate is NOT persisted: the
/// store's `record_injection` API has no shadow channel and the
/// lessons table no shadow columns (schema change outside this
/// task's file scope) — withheld occurrences are visible in the
/// injection log as `included = false` rows; aggregating
/// `followed_withheld` beside `followed_injected` stays an open gap.
pub(in crate::agent) fn lesson_followed(
    text: &str,
    exclude: &[String],
    later_arg_strings: &[String],
) -> bool {
    let keys = lesson_action_keys(text, exclude);
    if keys.is_empty() {
        return false;
    }
    later_arg_strings.iter().any(|args| {
        let lower = args.to_ascii_lowercase();
        keys.iter().any(|k| lower.contains(k.as_str()))
    })
}

/// Real-failure gate for on-failure lesson retrieval (pc16, Opus
/// Runde 3): only genuine tool failures may trigger a lesson lookup.
/// Read-class exploration errors (a missing file for `fs.read` /
/// `fs.ls`, a no-match `fs.grep`) are normal discovery outcomes, not
/// failures — gating on the memory crate's error-class heuristic
/// ([`primecortex_memory::expel::classify_error_string`], the live
/// taxonomy available to core; the pc15 eval taxonomy is
/// episode/post-hoc and not a core dependency):
/// `loop_guard`/`cancelled` never fire, `not_found` never fires for
/// read-class tools (fs.read/fs.ls/fs.grep or a name containing
/// read/grep), and fs.grep no-match/`exit 1` wording never fires.
/// Everything else (denied, parse_error, tool_error, not_found from a
/// mutating tool, …) is a real failure for lesson purposes.
pub(in crate::agent) fn lesson_error_gate(call_name: &str, raw_error: &str) -> bool {
    let class = primecortex_memory::expel::classify_error_string(raw_error);
    if matches!(class.as_str(), "loop_guard" | "cancelled") {
        return false;
    }
    let lower_name = call_name.to_ascii_lowercase();
    let lower_error = raw_error.to_ascii_lowercase();
    let read_class = lower_name == "fs.grep"
        || lower_name == "fs.read"
        || lower_name == "fs.ls"
        || lower_name.contains("read")
        || lower_name.contains("grep");
    if read_class && class == "not_found" {
        return false;
    }
    if lower_name == "fs.grep"
        && (lower_error.contains("no matches")
            || lower_error.contains("exit code 1")
            || lower_error.contains("exit status: 1")
            || lower_error.contains("exit status 1"))
    {
        return false;
    }
    true
}

/// Synthetic stable item id for learned items without a store id
/// (reflections carry none; id-less playbook bullets may): a
/// content hash, so credit assignment can recognise the same item
/// across turns. `ledger_text_hash` is the session store's SHA-256
/// hex helper (16 hex chars are ample for a diagnostic id).
pub(in crate::agent) fn synthetic_injection_id(prefix: &str, material: &str) -> String {
    let hash = crate::session_store::ledger_text_hash(material);
    // FIXED (T50): was `&hash[..16]` — a short hash panicked on
    // out-of-range; hex is ASCII, cut via the boundary helper.
    format!(
        "{prefix}:{}",
        primecortex_types::text::truncate_bytes(&hash, 16)
    )
}

/// Render state-retrieval hits as a dynamic-suffix block under a
/// hard char cap (each entry whitespace-collapsed to 300 chars).
/// Empty hits render `""` — the caller then changes nothing.
pub(in crate::agent) fn render_state_hits(
    hits: &[primecortex_types::MemoryEntry],
    header: &str,
    cap_chars: usize,
) -> String {
    if hits.is_empty() || cap_chars == 0 {
        return String::new();
    }
    let mut out = format!("\n\n## {header}\n");
    for hit in hits {
        let collapsed: String = hit
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(300)
            .collect();
        let line = format!("- {collapsed}\n");
        if out.chars().count() + line.chars().count() > cap_chars {
            break;
        }
        out.push_str(&line);
    }
    if out.contains("\n- ") {
        out.chars().take(cap_chars).collect()
    } else {
        String::new()
    }
}

/// State signature of the turn that just finished, derived from
/// the turn slice of the transcript (the messages from this turn's
/// opening user message on — the last user message, since tool
/// turns add no further user messages; documented heuristic):
/// touched paths from tool-call arguments, falling back to paths
/// named in the prompt when no tool ran; tool errors from error
/// tool results, normalized + classified with the turn signal
/// (`loop_guard`/`tool_error`/`correction`/`none` precedence in
/// [`primecortex_memory::expel::error_class_from_parts`]).
pub(in crate::agent) fn state_signature_for_turn(
    history: &[Message],
    cwd: &str,
    signal: &crate::reflect::TurnSignal,
) -> primecortex_memory::expel::StateSignature {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let slice = &history[start..];
    let mut touched_paths: Vec<String> = Vec::new();
    for message in slice {
        for part in &message.content {
            if let ContentPart::ToolCall { arguments, .. } = part {
                paths_from_json_value(arguments, cwd, &mut touched_paths);
            }
        }
    }
    if touched_paths.is_empty() {
        for message in slice.iter().filter(|m| m.role == Role::User) {
            for path in paths_mentioned_in_text(&message.plain_text(), cwd) {
                if !touched_paths.contains(&path) {
                    touched_paths.push(path);
                }
            }
        }
    }
    let mut raw_errors: Vec<String> = Vec::new();
    for message in slice {
        for part in &message.content {
            if let ContentPart::ToolResult {
                content, is_error, ..
            } = part
                && *is_error
            {
                let text = tool_content_error_text(content);
                if !text.trim().is_empty() && !raw_errors.contains(&text) {
                    raw_errors.push(text);
                }
            }
        }
    }
    let mut normalized_errors: Vec<String> = Vec::new();
    for raw in &raw_errors {
        let normalized = primecortex_memory::expel::normalize_error_string(raw);
        if !normalized.is_empty() && !normalized_errors.contains(&normalized) {
            normalized_errors.push(normalized);
        }
        if normalized_errors.len() >= 3 {
            break;
        }
    }
    primecortex_memory::expel::StateSignature {
        repo_id: primecortex_memory::expel::normalize_repo_id(cwd),
        touched_paths,
        error_class: primecortex_memory::expel::error_class_from_parts(
            signal.tool_errors || !raw_errors.is_empty(),
            signal.loop_guard_stopped,
            signal.user_correction,
            &raw_errors,
        ),
        normalized_errors,
    }
}

/// One probation-admitted, non-stale lesson selected for rendering,
/// with its followed-proxy exclusion tokens (pc16).
pub(in crate::agent) struct EligibleLesson {
    pub(in crate::agent) lesson: primecortex_memory::Lesson,
    pub(in crate::agent) exclude: Vec<String>,
}

/// Shared render tail for every pc16 lesson injection event
/// (turn-start, first-touch, on-failure): appends injection-plan
/// rows for stale (`store:stale`) and probation-withheld
/// (`store:probation`) shadow lessons as `included = false`, plans
/// the admitted lessons against the REMAINING dedicated lesson
/// budget ([`LESSON_INJECTION_TURN_BUDGET_CHARS`] minus this turn's
/// already-rendered lesson chars, Wave 4 — counted separately from
/// the shared [`MAX_LEARNED_CONTEXT_CHARS`] plan so profile
/// preferences cannot starve lessons; dropped → `included = false`,
/// provenance `store:budget`, exactly as under the shared plan),
/// and appends the rendered ≤[`LESSON_INJECTION_MAX_CHARS`] block at
/// the TAIL of the dynamic suffix. Marks each planned lesson's scope
/// glob served (≤1 injection event per scope per turn); only
/// INCLUDED lessons join the attribution list ([`RenderedLesson`]).
///
/// Shadow evidence (Wave 4): when `shadow_store` is `Some` (the
/// caller passes it only when the lesson-store mode allows writes,
/// so a frozen `ReadOnly` store is never written), each
/// probation-shadow row and each holdout `store:shadow` row also
/// increments the lesson's `shadow_eligible` counter via
/// [`primecortex_memory::MemoryStore::record_lesson_shadow`],
/// best-effort like other learning writes.
///
/// Holdout shadow (Opus Runde 6 Q4): under
/// [`LessonStoreMode::Holdout`] the retrieval/planning above runs
/// UNCHANGED, but the admitted lessons never render — each would-be
/// rendered line is logged `included = false` with provenance
/// `store:shadow` (budget-dropped ones stay `store:budget`, exactly
/// the outcome they would have had on the `on` arm), `state.rendered`
/// stays empty (so no attribution can move), and no block reaches
/// the dynamic suffix. Stale/probation rows keep their provenance:
/// they log what the `on` arm would have logged for them.
#[allow(clippy::too_many_arguments)]
pub(in crate::agent) fn append_lesson_injections(
    admitted: Vec<EligibleLesson>,
    shadow: Vec<primecortex_memory::Lesson>,
    stale: Vec<primecortex_memory::Lesson>,
    holdout: bool,
    header: &str,
    dynamic_context: &mut String,
    injection_plan: &mut Vec<InjectionPlanRow>,
    state: &mut LessonTurnState,
    shadow_store: Option<&primecortex_memory::MemoryStore>,
) {
    let collapsed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let estimated_chars =
        |text: &str| i64::try_from(collapsed(text).chars().count() + 3).unwrap_or(i64::MAX);
    for lesson in &stale {
        injection_plan.push((
            "lesson".to_owned(),
            lesson.id.clone(),
            estimated_chars(&lesson.text),
            "store:stale".to_owned(),
            false,
        ));
        // LEARN-2: a stale row does NOT mark its scope served — if
        // the target appears later in the same turn, a subsequent
        // touch must still be able to render the lesson.
    }
    for lesson in &shadow {
        injection_plan.push((
            "lesson".to_owned(),
            lesson.id.clone(),
            estimated_chars(&lesson.text),
            "store:probation".to_owned(),
            false,
        ));
        if let Some(store) = shadow_store {
            let _ = store.record_lesson_shadow(&lesson.id);
        }
    }
    // Rendered lines under the per-event 400-char block cap (header
    // included): each lesson line is truncated to the remaining
    // block room (never half a line past the cap).
    let mut block_used = header.chars().count();
    let mut planned: Vec<(EligibleLesson, String)> = Vec::new();
    for eligible in admitted {
        // T35 item 4: at most 3 lessons rendered per turn total.
        if state.rendered.len() + planned.len() >= LESSON_INJECTION_TOP_K {
            break;
        }
        if block_used >= LESSON_INJECTION_MAX_CHARS {
            break;
        }
        let remaining = LESSON_INJECTION_MAX_CHARS - block_used;
        if remaining <= 3 {
            break;
        }
        let text: String = collapsed(&eligible.lesson.text)
            .chars()
            .take(remaining - 3)
            .collect();
        if text.is_empty() {
            continue;
        }
        let line = match (eligible.lesson.verdict_seq, state.current_seq) {
            (Some(seq), Some(cur)) => {
                format!(
                    "- {text} (learned {} requests ago)\n",
                    cur.saturating_sub(seq)
                )
            }
            _ => format!("- {text}\n"),
        };
        block_used += line.chars().count();
        planned.push((eligible, line));
    }
    if planned.is_empty() {
        return;
    }
    let metas: Vec<InjectionCandidate> = planned
        .iter()
        .enumerate()
        .map(|(idx, (eligible, line))| InjectionCandidate {
            kind: "lesson",
            item_id: eligible.lesson.id.clone(),
            provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
            chars: line.chars().count() + if idx == 0 { header.chars().count() } else { 0 },
        })
        .collect();
    // LEARN-7 ONE hard cap: lessons plan against BOTH the dedicated
    // per-turn lesson budget AND the room left under the shared
    // [`MAX_LEARNED_CONTEXT_CHARS`] cap in the current dynamic
    // suffix (header charged to the first line) — a full shared
    // pool budget-drops the lesson instead of appending past 6,000.
    let remaining_dedicated =
        LESSON_INJECTION_TURN_BUDGET_CHARS.saturating_sub(state.rendered_chars);
    let shared_remaining =
        MAX_LEARNED_CONTEXT_CHARS.saturating_sub(dynamic_context.chars().count());
    let budget = remaining_dedicated.min(shared_remaining);
    let flags = plan_injection_budget(&metas, budget);
    let mut block = String::new();
    let mut charged_header = false;
    for ((eligible, line), included) in planned.into_iter().zip(&flags) {
        let EligibleLesson { lesson, exclude } = eligible;
        state.served_scope_globs.insert(lesson.scope_glob.clone());
        // Holdout shadow: a would-be render logs `store:shadow`
        // instead of rendering; budget-dropped lessons keep their
        // `on`-arm outcome label (`store:budget`), so both arms'
        // logs stay comparable row for row.
        let (plan_provenance, plan_included) = if holdout && *included {
            (
                crate::session_store::INJECTION_PROVENANCE_STORE_SHADOW.to_owned(),
                false,
            )
        } else if *included {
            (
                crate::session_store::INJECTION_PROVENANCE_STORE.to_owned(),
                true,
            )
        } else {
            ("store:budget".to_owned(), false)
        };
        injection_plan.push((
            "lesson".to_owned(),
            lesson.id.clone(),
            i64::try_from(line.chars().count()).unwrap_or(i64::MAX),
            plan_provenance,
            plan_included,
        ));
        if *included {
            // Charge the dedicated turn budget (holdout charges its
            // would-be renders identically, keeping both arms'
            // budget outcomes comparable row for row).
            state.rendered_chars += line.chars().count();
            if !charged_header {
                charged_header = true;
                state.rendered_chars += header.chars().count();
            }
            if holdout && let Some(store) = shadow_store {
                let _ = store.record_lesson_shadow(&lesson.id);
            }
        }
        if *included && !holdout {
            if block.is_empty() {
                block.push_str(header);
            }
            block.push_str(&line);
            state.rendered.push(RenderedLesson {
                id: lesson.id,
                text: lesson.text,
                action: lesson.structure.action.clone(),
                exclude,
                sent_at_call: None,
            });
        }
    }
    if !block.is_empty() {
        dynamic_context.push_str(&block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_cwd(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pc-learn2-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture cwd");
        dir
    }

    // LEARN-2 (transfer): a lesson scoped to `output/**` learned in
    // an earlier session must NOT be stale-blocked in a fresh
    // workspace where `output/` does not exist yet, when the
    // current touch/prompt path is the very target it scopes.
    #[test]
    fn fresh_workspace_scope_matching_trigger_is_not_stale() {
        let dir = fresh_cwd("transfer");
        let cwd = dir.to_string_lossy().into_owned();
        assert!(
            !lesson_scope_is_stale_for_trigger("output/**", &cwd, Some("output/result.txt")),
            "dir-scoped lesson transfers to the not-yet-created target"
        );
        assert!(
            !lesson_scope_is_stale_for_trigger(
                "output/result.txt",
                &cwd,
                Some("output/result.txt")
            ),
            "exact-file lesson transfers to its own file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // LEARN-2 (really stale): when the triggering path does not
    // match the scope and the scope's literal prefix is gone from
    // this workspace, the lesson IS stale — with no triggering
    // path at all (on-failure injection) the existence rule stands.
    #[test]
    fn scope_missing_and_unmatched_trigger_is_stale() {
        let dir = fresh_cwd("stale");
        let cwd = dir.to_string_lossy().into_owned();
        assert!(
            lesson_scope_is_stale_for_trigger("legacy/**", &cwd, Some("src/main.rs")),
            "unmatched trigger + missing prefix = stale"
        );
        assert!(
            lesson_scope_is_stale_for_trigger("legacy/**", &cwd, None),
            "no trigger + missing prefix = stale"
        );
        // Prefix present again -> not stale even for unmatched paths.
        std::fs::create_dir_all(dir.join("legacy")).expect("fixture prefix");
        assert!(
            !lesson_scope_is_stale_for_trigger("legacy/**", &cwd, Some("src/main.rs")),
            "existing prefix is not stale"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // LEARN-7: the learned-context hard cap is enforced across
    // turn-start pool + lessons — a full shared pool leaves no room
    // and the lesson is budget-dropped, never appended past the cap.
    #[test]
    fn lesson_append_respects_shared_hard_cap() {
        let mut lesson = primecortex_memory::Lesson::new(
            "hard cap advice for widget_check_symbol in crates/foo/widget.rs",
            primecortex_memory::LessonProvenance::verified("s1".to_owned(), "s1".to_owned(), 1),
        );
        lesson.id = "lesson-cap-1".to_owned();
        lesson.scope_glob = "crates/foo/**".to_owned();
        lesson.probation = false;
        let eligible = EligibleLesson {
            lesson,
            exclude: Vec::new(),
        };
        let mut state = LessonTurnState::default();
        let mut dynamic = "x".repeat(MAX_LEARNED_CONTEXT_CHARS);
        let mut plan: Vec<InjectionPlanRow> = Vec::new();
        append_lesson_injections(
            vec![eligible],
            Vec::new(),
            Vec::new(),
            false,
            LESSON_SCOPE_HEADER,
            &mut dynamic,
            &mut plan,
            &mut state,
            None,
        );
        assert_eq!(
            dynamic.chars().count(),
            MAX_LEARNED_CONTEXT_CHARS,
            "nothing appended past the hard cap"
        );
        assert!(state.rendered.is_empty(), "lesson not rendered at cap");
        assert!(
            plan.iter().any(|r| r.3 == "store:budget" && !r.4),
            "lesson logged budget-dropped: {plan:?}"
        );
    }

    // LEARN-7: reflection rows must reflect the assembled output —
    // a partially rendered reflection block is stripped whole and
    // reports not-included.
    #[test]
    fn partial_reflection_block_is_stripped_and_not_rendered() {
        let block = "\n\n## Reflections from earlier turns\n- [manual] partial text here\n";
        // SAFETY-UTF8: `block` is ASCII; `len() - 10` is a boundary.
        #[allow(clippy::string_slice)]
        let partial = &block[..block.len() - 10];
        let mut dynamic = format!("{}{}", "x".repeat(50), partial);
        assert!(!reflection_fully_rendered(&dynamic, block));
        strip_partial_block_suffix(&mut dynamic, block);
        assert_eq!(dynamic, "x".repeat(50), "partial reflection tail removed");
    }

    // LEARN-2: a stale row must not mark its scope served for the
    // turn — if the file appears mid-turn, a later touch in the
    // same turn can still render the lesson.
    #[test]
    fn stale_row_does_not_mark_scope_served() {
        let mut lesson = primecortex_memory::Lesson::new(
            "stale scope advice for widget_check_symbol",
            primecortex_memory::LessonProvenance::verified("s1".to_owned(), "s1".to_owned(), 1),
        );
        lesson.id = "lesson-stale-1".to_owned();
        lesson.scope_glob = "output/**".to_owned();
        lesson.probation = false;
        let mut state = LessonTurnState::default();
        let mut dynamic = String::new();
        let mut plan: Vec<InjectionPlanRow> = Vec::new();
        append_lesson_injections(
            Vec::new(),
            Vec::new(),
            vec![lesson],
            false,
            LESSON_SCOPE_HEADER,
            &mut dynamic,
            &mut plan,
            &mut state,
            None,
        );
        assert!(
            state.served_scope_globs.is_empty(),
            "stale rows never mark a scope served"
        );
        assert!(dynamic.is_empty(), "stale lessons never render");
        assert!(
            plan.iter().any(|r| r.3 == "store:stale" && !r.4),
            "stale row still logged: {plan:?}"
        );
    }
}
