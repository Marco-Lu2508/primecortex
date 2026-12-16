//! Verified sub-trajectory mining: fail -> change -> pass episodes in one turn.

use primecortex_types::Message;

use super::super::*;

/// Hard cap on one mined sub-trajectory lesson's text, in Unicode
/// scalar characters (pc27 — mirrors the trace-arm excerpt cap,
/// `TRACE_EXCERPT_CHAR_CAP = 600` in primecortex-eval, which core
/// cannot import): the changing calls' excerpt, never the full
/// transcript.
pub(in crate::agent) const SUB_TRAJECTORY_EXCERPT_CHAR_CAP: usize = 600;

/// Coverage floor (pc27): a task family whose mining attempts reach
/// this count without ever producing a verified sub-lesson warns
/// once per qualifying turn (see [`mine_sub_trajectories`]).
pub(in crate::agent) const SUB_TRAJECTORY_COVERAGE_MIN_ATTEMPTS: usize = 5;

/// Verify-family programs of a `shell.run` command (pc27 check
/// identity): argv[0]'s file name (and the grandchild for the
/// `cargo <subcommand>` shape) classify the check. Narrow on
/// purpose — a check the miner cannot name is never mined.
pub(in crate::agent) fn shell_check_programs(command: &str) -> Vec<String> {
    let mut tokens = command.split_whitespace();
    let first = tokens.next().unwrap_or_default();
    if first.is_empty() {
        return Vec::new();
    }
    let program = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .to_ascii_lowercase();
    let mut out = vec![program.clone()];
    if program == "cargo"
        && let Some(sub) = tokens.next()
    {
        out.push(format!("cargo {}", sub.to_ascii_lowercase()));
    }
    out
}

/// Whether a tool name/command pair counts as a CHECK for
/// sub-trajectory mining (pc27): the shell exit-code family
/// (`shell.run`, `code.exec`, PTY shell) plus tools whose name
/// contains `verify`/`check`/`test`/`lint`. The PASS signal is
/// always the tool's own result payload (see
/// [`subtraj_check_signal`]), never the model's say-so.
pub(in crate::agent) fn is_check_tool(name: &str, arguments: &serde_json::Value) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.") {
        return true;
    }
    // Whole-word segments only (LEARN-1): a substring rule would
    // count unrelated tools such as `latest_news` ("test" inside).
    let segment_check = lower.split(|c: char| !c.is_alphanumeric()).any(|segment| {
        matches!(
            segment,
            "verify"
                | "verified"
                | "verification"
                | "check"
                | "checks"
                | "checking"
                | "test"
                | "tests"
                | "testing"
                | "lint"
                | "linting"
        )
    });
    segment_check
        || shell_check_programs(&arg_command(arguments))
            .iter()
            .any(|p| {
                p == "cargo test"
                    || p == "cargo clippy"
                    || p == "cargo check"
                    || p == "cargo build"
                    || p.ends_with("test")
                    || p.ends_with("clippy")
            })
}

/// First `command`/`cmd` string argument of a call (one level —
/// check commands are flat shell invocations by construction).
pub(in crate::agent) fn arg_command(arguments: &serde_json::Value) -> String {
    let Some(map) = arguments.as_object() else {
        return String::new();
    };
    for key in ["command", "cmd"] {
        if let Some(serde_json::Value::String(s)) = map.get(key) {
            return s.clone();
        }
    }
    String::new()
}

/// The check verdict a tool result carries (pc27): `Some(true)` =
/// pass, `Some(false)` = fail, `None` = NO signal (an unknown
/// result shape never counts as a pass). Signal rules, documented
/// and deliberately narrow:
/// - an enclosing `is_error` result is a fail (the dispatch
///   itself failed — denied/blocked/unknown tool), never a pass;
/// - a JSON object with a numeric `exit_code` (the `shell.run` /
///   `code.exec` envelope): `0` passes, any other value fails,
///   a `timed_out` flag fails regardless;
/// - a JSON object with a boolean `passed`/`success` field:
///   that boolean is the verdict;
/// - anything else: no signal (see the module docs — an ordinary
///   successful read/fs call is NOT a check pass).
pub(in crate::agent) fn subtraj_check_signal(
    is_error: bool,
    content: &serde_json::Value,
) -> Option<bool> {
    if is_error {
        return Some(false);
    }
    let map = content.as_object()?;
    if map.get("timed_out").and_then(|v| v.as_bool()) == Some(true) {
        return Some(false);
    }
    if let Some(code) = map.get("exit_code").and_then(|v| v.as_i64()) {
        return Some(code == 0);
    }
    for key in ["passed", "success"] {
        if let Some(verdict) = map.get(key).and_then(|v| v.as_bool()) {
            return Some(verdict);
        }
    }
    None
}

/// Whether a call CHANGES something for sub-trajectory purposes
/// (pc27): a mutating-class call — a write/edit tool
/// ([`is_mutating_tool_name`]), a shell/code/pty call (which may
/// mutate through its command), or a tool whose own definition
/// declares `mutates` — that is not itself a check call. Pure
/// reads never count as the fix: the segment must contain a call
/// that could have changed the checked state, which is what "the
/// agent changed something" means mechanically here. (Shell
/// verification commands are checks, not changes; a non-check
/// shell command between fail and pass counts as changing.)
pub(in crate::agent) fn subtraj_is_changing_call(
    name: &str,
    arguments: &serde_json::Value,
    def_mutates: Option<bool>,
) -> bool {
    if is_check_tool(name, arguments) {
        return false;
    }
    if is_mutating_tool_name(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.") {
        return true;
    }
    def_mutates == Some(true)
}

/// One-line excerpt line for a call (pc27, trace-arm shape):
/// `name target-path[: command] → ok|error: <result first line>`,
/// truncated; file contents and full tool outputs never enter.
/// Same anti-leak rules as the trace arm in primecortex-eval
/// (which core cannot import — mirrored here).
pub(in crate::agent) fn subtraj_excerpt_line(
    name: &str,
    arguments: &serde_json::Value,
    cwd: &str,
    is_error: bool,
    result_summary: &str,
) -> String {
    let mut line = name.to_owned();
    let paths = lesson_target_paths(arguments, cwd);
    if let Some(path) = paths.first() {
        line.push(' ');
        line.push_str(path);
    }
    let command = arg_command(arguments);
    if !command.is_empty() {
        line.push_str(": ");
        line.push_str(
            &command
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or_default()
                .chars()
                .take(140)
                .collect::<String>(),
        );
    } else if paths.is_empty()
        && let Some(map) = arguments.as_object()
        && !map.is_empty()
    {
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort_unstable();
        line.push_str(&format!(" {{{}}}", keys.join(",")));
    }
    line.push_str(if is_error {
        " → error: "
    } else {
        " → ok: "
    });
    line.push_str(result_summary);
    line.chars().take(200).collect()
}

/// One-line result summary for an excerpt line (pc27, trace-arm
/// shape): first non-empty line of a string payload (or of a
/// well-known string field), else compact JSON — always truncated.
pub(in crate::agent) fn subtraj_result_summary(content: &serde_json::Value) -> String {
    let first_line = |s: &str| -> String {
        s.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect()
    };
    match content {
        serde_json::Value::String(s) => first_line(s),
        serde_json::Value::Object(map) => {
            for key in ["output", "stdout", "stderr", "text", "message", "error"] {
                if let Some(serde_json::Value::String(s)) = map.get(key) {
                    let line = first_line(s);
                    if !line.is_empty() {
                        return line;
                    }
                }
            }
            content.to_string().chars().take(160).collect()
        }
        other => other.to_string().chars().take(160).collect(),
    }
}

/// One verified sub-trajectory segment mined from the turn slice
/// (pc27): first check failure → changing calls → same-check pass.
pub(in crate::agent) struct SubTrajectory {
    /// Normalized error signature of the FIRST failure (pc12 rule).
    pub(in crate::agent) signature: String,
    /// Scope glob derived from the segment's affected paths (the
    /// first failure's + the fix calls' target paths).
    pub(in crate::agent) scope_glob: String,
    /// Guidance naming the changing calls (T35: no result echo).
    pub(in crate::agent) text: String,
}

/// Mine verified sub-trajectories from one turn slice (pc27,
/// Opus Runde 6 Q3 step 1). Pattern, exactly: within the turn
/// slice (from the last user message), a CHECK call (see
/// [`is_check_tool`]) whose result carries a fail signal
/// ([`subtraj_check_signal`] `Some(false)` — a tool error or a
/// non-zero exit) is followed, later in the same slice, by a PASS
/// signal (`Some(true)`) of the SAME check — same tool name and
/// same command program (see [`shell_check_programs`]) — with at
/// least one CHANGING call (mutating-class, non-check — see
/// [`subtraj_is_changing_call`]) strictly between them. Each such
/// segment yields one [`SubTrajectory`]: signature = the first
/// failure's normalized error (pc12 [`normalize_error_string`]),
/// scope from the segment's affected paths
/// ([`lesson_scope_from_touched`]), text = the changing calls'
/// excerpt capped at 600 chars. Segments are mined in order and
/// never overlap: after a pass closes a segment, scanning resumes
/// after it; a check that fails again opens a fresh segment.
/// Segments without any changing call, and checks with no later
/// same-check pass, mine NOTHING (hard gate — no model judgment
/// is consulted anywhere in this fn).
pub(in crate::agent) fn mine_sub_trajectories(
    history: &[Message],
    cwd: &str,
    defs: &std::collections::HashMap<String, bool>,
) -> Vec<SubTrajectory> {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let slice = &history[start..];
    // Flatten to (call, result) pairs in transcript order; a call
    // without a recorded result (never dispatched) cannot open or
    // close a segment.
    let mut results: std::collections::HashMap<String, (bool, &serde_json::Value)> =
        std::collections::HashMap::new();
    for message in slice {
        for part in &message.content {
            if let ContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } = part
            {
                results
                    .entry(tool_call_id.clone())
                    .or_insert((*is_error, content));
            }
        }
    }
    struct CallRow<'a> {
        name: &'a str,
        arguments: &'a serde_json::Value,
        is_error: bool,
        content: &'a serde_json::Value,
        check: bool,
        check_key: String,
        signal: Option<bool>,
        def_mutates: Option<bool>,
    }
    let mut rows: Vec<CallRow<'_>> = Vec::new();
    for message in slice {
        for part in &message.content {
            if let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
                && let Some((is_error, content)) = results.get(id)
            {
                let check = is_check_tool(name, arguments);
                let programs = shell_check_programs(&arg_command(arguments));
                let check_key = format!("{}|{}", name.to_ascii_lowercase(), programs.join(","));
                rows.push(CallRow {
                    name,
                    arguments,
                    is_error: *is_error,
                    content,
                    check,
                    check_key,
                    signal: subtraj_check_signal(*is_error, content),
                    def_mutates: defs.get(&name.to_ascii_lowercase()).copied(),
                });
            }
        }
    }
    let mut out: Vec<SubTrajectory> = Vec::new();
    let mut i = 0usize;
    while i < rows.len() {
        let fail = &rows[i];
        if !fail.check || fail.signal != Some(false) {
            i += 1;
            continue;
        }
        // Raw signature text of this first failure.
        let raw_error = tool_content_error_text(fail.content);
        let signature = primecortex_memory::expel::normalize_error_string(&raw_error);
        if signature.is_empty() {
            i += 1;
            continue;
        }
        let fail_key = fail.check_key.clone();
        // Scan forward for the same-check pass with ≥1 changing call.
        let mut pass_idx: Option<usize> = None;
        let mut changing: Vec<usize> = Vec::new();
        for (j, row) in rows.iter().enumerate().skip(i + 1) {
            if row.check && row.check_key == fail_key && row.signal == Some(true) {
                pass_idx = Some(j);
                break;
            }
            if subtraj_is_changing_call(row.name, row.arguments, row.def_mutates) {
                changing.push(j);
            }
        }
        let Some(pass) = pass_idx else {
            // No later same-check pass: mine nothing for this fail;
            // a later fail of the same check may still open a
            // segment, so advance by one (never skip blindly).
            i += 1;
            continue;
        };
        if changing.is_empty() {
            // Pass without any change in between: not a fix — mine
            // nothing, and resume after the pass.
            i = pass + 1;
            continue;
        }
        let mut affected: Vec<String> = Vec::new();
        for idx in std::iter::once(i).chain(changing.iter().copied()) {
            for path in lesson_target_paths(rows[idx].arguments, cwd) {
                if !affected.contains(&path) {
                    affected.push(path);
                }
            }
        }
        // T35 item 3: guidance naming the changing calls, using
        // each excerpt line's prefix only (never its result echo).
        let mut actions: Vec<String> = Vec::new();
        for &idx in &changing {
            let row = &rows[idx];
            let line = subtraj_excerpt_line(
                row.name,
                row.arguments,
                cwd,
                row.is_error,
                &subtraj_result_summary(row.content),
            );
            let action = line
                .split('\u{2192}')
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !action.is_empty() && !actions.contains(&action) {
                actions.push(action);
            }
        }
        if actions.is_empty() {
            i = pass + 1;
            continue;
        }
        let text: String = format!(
            "When this check fails, fix it via {} and re-run the same check \
             instead of repeating the failing run.",
            actions.join(", ")
        )
        .chars()
        .take(SUB_TRAJECTORY_EXCERPT_CHAR_CAP)
        .collect();
        if !text.trim().is_empty() {
            out.push(SubTrajectory {
                signature,
                scope_glob: lesson_scope_from_touched(&affected),
                text,
            });
        }
        i = pass + 1;
    }
    out
}

/// Coverage-floor note (pc27): true when the turn's task family
/// has ≥ [`SUB_TRAJECTORY_COVERAGE_MIN_ATTEMPTS`] mining attempts
/// and still zero verified sub-lessons, so the post-turn pass
/// warns once on stderr. Honest-minimal accounting (no new
/// schema): an "attempt" is one failed check call in the turn
/// slice (see [`subtraj_failed_check_count`]); the family is the
/// turn's expel task slug — a turn that mined nothing after ≥5
/// failed checks, with zero sub-trajectory lessons stored for
/// that slug's scope probe, reports the floor. This fn only
/// decides; the caller renders the note.
pub(in crate::agent) fn subtraj_coverage_note(
    failed_checks: usize,
    mined: usize,
    stored_sub_lessons_for_slug: usize,
) -> bool {
    failed_checks >= SUB_TRAJECTORY_COVERAGE_MIN_ATTEMPTS
        && mined == 0
        && stored_sub_lessons_for_slug == 0
}

/// Count failed check calls in the turn slice (pc27 coverage
/// input): check calls whose result carries a fail signal.
pub(in crate::agent) fn subtraj_failed_check_count(history: &[Message]) -> usize {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let mut results: std::collections::HashMap<String, (bool, &serde_json::Value)> =
        std::collections::HashMap::new();
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } = part
            {
                results
                    .entry(tool_call_id.clone())
                    .or_insert((*is_error, content));
            }
        }
    }
    let mut count = 0usize;
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
                && is_check_tool(name, arguments)
                && let Some((is_error, content)) = results.get(id)
                && subtraj_check_signal(*is_error, content) == Some(false)
            {
                count += 1;
            }
        }
    }
    count
}

/// Persist mined sub-trajectories as narrow lessons (pc27 write
/// path): trigger `on_failure`, signature = the segment's
/// normalized first-failure signature, scope from the segment's
/// affected paths, text = the changing calls' excerpt. Provenance
/// is [`LessonProvenance::sub_trajectory`] — `verified_outcome`
/// stays `false`; the store admits the row through the sub flag
/// (the whole-episode gate is unchanged). Episodes whose mutating
/// calls touched test/verifier files write NOTHING (same
/// instrument-editing refusal as [`write_distilled_lesson`]).
/// Dedup: an identical (scope, signature, normalized text) lesson
/// already stored is not rewritten. Best effort throughout.
/// Returns the number of lessons actually written.
pub(in crate::agent) fn write_sub_trajectory_lessons(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    session_id: &str,
    cwd: &str,
    history: &[Message],
    segments: &[SubTrajectory],
) -> usize {
    if !lesson_store_mode.allows_writes() || segments.is_empty() {
        return 0;
    }
    let mutating = episode_mutating_touched_paths(history, cwd);
    if mutating.iter().any(|p| path_is_test_or_verifier(p))
        && !prompt_explicitly_requests_tests(history)
    {
        return 0;
    }
    let Some(store) = profile_store else {
        return 0;
    };
    let Ok(guard) = store.lock() else {
        return 0;
    };
    let now = chrono::Utc::now().timestamp();
    let mut written = 0usize;
    for segment in segments {
        // T35 item 3: shared validator gate before the write.
        if !primecortex_memory::lessons_quality::validate_lesson_text(&segment.text).passed {
            continue;
        }
        let normalized_new = primecortex_memory::normalize_text(&segment.text);
        let duplicate = guard
            .lessons_for_error(&segment.signature)
            .map(|hits| {
                hits.iter().any(|l| {
                    l.trigger == primecortex_memory::LessonTrigger::OnFailure
                        && l.scope_glob == segment.scope_glob
                        && primecortex_memory::normalize_text(&l.text) == normalized_new
                })
            })
            .unwrap_or(false);
        if duplicate {
            continue;
        }
        let mut lesson = primecortex_memory::Lesson::new(
            segment.text.clone(),
            primecortex_memory::LessonProvenance::sub_trajectory(
                session_id.to_owned(),
                session_id.to_owned(),
                now,
            ),
        );
        lesson.scope_glob = segment.scope_glob.clone();
        lesson.trigger = primecortex_memory::LessonTrigger::OnFailure;
        lesson.error_signature = Some(segment.signature.clone());
        if guard.upsert_lesson(&lesson).is_ok() {
            written += 1;
        }
    }
    written
}

/// Lesson attribution at turn end (pc16): for every lesson REALLY
/// rendered this turn (`sent_at_call` set — budget-dropped, stale
/// and probation-withheld lessons never reach here), call
/// `record_injection` exactly once with the strict action-predicate
/// followed proxy ([`lesson_followed`] over the tool calls logged
/// after the lesson first rode a provider call) and
/// `task_passed = signal.verified_success()` (the same verified
/// evidence the costly-success gate uses; neutral/label-only clean
/// turns do not pass). Under `ReadOnly` this is a frozen read
/// instead (see the branch below); under `Off` nothing happens.
/// Writes are best effort; a missing store or
/// poisoned lock skips attribution silently (learning, not control
/// flow). Cancelled turns never reach the learning pass, so they
/// record nothing.
pub(in crate::agent) fn attribute_rendered_lessons(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    rendered: &[RenderedLesson],
    call_log: &[String],
    signal: &crate::reflect::TurnSignal,
) {
    if rendered.is_empty() {
        return;
    }
    // Off arm: no attribution at all (empty-store behaviour) — no
    // store access, no log. ReadOnly arm below: frozen reads only.
    // Holdout arm: nothing was rendered (shadow retrieval), so
    // there is never anything to attribute — explicit early return
    // keeps that invariant visible instead of relying on the
    // rendered list merely being empty today.
    if lesson_store_mode == LessonStoreMode::Off || lesson_store_mode.is_holdout() {
        return;
    }
    let Some(store) = profile_store else {
        return;
    };
    let Ok(guard) = store.lock() else {
        return;
    };
    if lesson_store_mode.is_frozen() {
        // Frozen store (Opus Runde 3): attribution is a READ-ONLY
        // pass — `record_injection_frozen` fetches each rendered
        // lesson without moving counters, probation or
        // `last_used_at`, so the snapshot hash stamped into this
        // turn's trace still describes the store afterwards.
        // Logged once per turn so the freeze is never silent.
        let mut frozen = 0usize;
        for lesson in rendered {
            if lesson.sent_at_call.is_some() {
                let _ = guard.record_injection_frozen(&lesson.id);
                frozen += 1;
            }
        }
        if frozen > 0 {
            eprintln!(
                "primecortex: WARN lesson attribution frozen (lesson_store_mode=readonly): \
                 {frozen} rendered lesson(s) read-only, counters unchanged"
            );
        }
        return;
    }
    let outcome = if signal.verified_success() {
        primecortex_memory::InjectionOutcome::Passed
    } else if signal.explicit_outcome == Some(false) {
        // LEARN-3: only an explicit checker/eval failure is a
        // verified failure; a merely unverified turn is neutral and
        // must never accrue harmful or quarantine the lesson.
        primecortex_memory::InjectionOutcome::Failed
    } else {
        primecortex_memory::InjectionOutcome::Unknown
    };
    for lesson in rendered {
        let Some(idx) = lesson.sent_at_call else {
            continue;
        };
        let later = &call_log[idx.min(call_log.len())..];
        // T46: new followed proxy (tool-name + arguments channel);
        // old proxy kept as fallback for legacy call logs.
        let followed = super::followed::lesson_followed_v2(&lesson.text, &lesson.exclude, later)
            || lesson_followed(&lesson.text, &lesson.exclude, later);
        let _ = guard.record_injection_outcome(&lesson.id, followed, outcome);
        // T46: mirror into the utility keyspace with the
        // efficiency-aware classification (in-turn verified
        // success stays a valid pass signal; baseline = task-p50).
        let baseline = signal.task_p50_steps.filter(|p| *p > 0).map(|p| p as f64);
        let steps_i = i64::try_from(signal.steps).ok();
        let _ = guard.record_lesson_verdict_outcome(
            &lesson.id,
            followed,
            signal.verified_success(),
            steps_i,
            baseline,
            chrono::Utc::now().timestamp(),
        );
        // T35 item 5: never followed + past the p50 baseline
        // demotes after K=2 such turns (store retrieval).
        let over_baseline = signal
            .task_p50_steps
            .is_some_and(|p50| p50 > 0 && signal.steps > p50);
        if !followed && over_baseline {
            let _ = guard.record_unhelpful_injection(&lesson.id);
        }
    }
}
