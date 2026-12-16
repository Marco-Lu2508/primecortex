//! Discovered-procedure mining (T32): a turn that finished cleanly
//! still teaches when the successful path was *discovered* inside
//! it — a call failed and a changed retry worked, a verification
//! failed then passed, or a long exploration compressed into a
//! short final path. One lesson per pattern, distilled to
//! "When <trigger>, <action>" form (live reflector draft when a
//! real provider is configured, deterministic template otherwise)
//! and hard-guarded: no task answer values, no secrets, no
//! absolute temp paths, no ports may survive into the stored text
//! ([`guard_discovered_text`]).
//!
//! Scope is the turn-start *structure fingerprint*
//! ([`TurnStructure`], computed in `turn_setup` before the turn
//! can pollute the workspace listing), never the absolute cwd or
//! origin. Provenance is `sub_trajectory`: the fail→success
//! segment inside the turn is the evidence, exactly like the
//! pc27 miner — `verified_outcome` stays `false` and the
//! whole-episode gates are untouched. A turn that does not finish
//! cleanly mines nothing here.

use std::sync::Arc;

use primecortex_provider::Provider;
use primecortex_types::Message;

use super::super::*;
use super::subtraj::{arg_command, shell_check_programs, subtraj_check_signal};

/// Tool calls (resulted) in the turn slice needed before a long
/// exploration counts as "exploration" (T32 pattern (c)).
pub(crate) const DISCOVERED_EXPLORATION_MIN_CALLS: usize = 6;

/// Structure identity of the turn, captured at turn start: the
/// workspace fingerprint scope (`fpws:…`, empty when the cwd
/// cannot be listed) and the path-only web probe (`fpweb:…`,
/// empty when the prompt carries no URL). Computed before any
/// tool runs so files the turn itself creates cannot change the
/// identity the lesson is scoped to.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnStructure {
    /// Workspace fingerprint scope (`fpws:<hash16>`) or empty.
    pub workspace_scope: String,
    /// Path-only web probe (`fpweb:<hash16>`) or empty.
    pub web_path_probe: String,
}

impl TurnStructure {
    /// Compute the structure identity for a turn about to start.
    #[must_use]
    pub fn at_turn_start(cwd: &str, user_text: &str) -> Self {
        let workspace_scope =
            primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
        let web_path_probe = first_http_url(user_text)
            .map(|url| primecortex_memory::web_path_probe(&url))
            .unwrap_or_default();
        Self {
            workspace_scope,
            web_path_probe,
        }
    }
}

/// First `http://`/`https://` URL token in `text`, if any.
fn first_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '<' | '>' | ',' | ';'));
        let lower = token.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(token.to_owned());
        }
    }
    None
}

/// Which T32 pattern a fact came from (one lesson per pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscoveredKind {
    /// (a) a call failed, the same tool/program then succeeded
    /// with changed arguments.
    FailedRetry,
    /// (b) a verification run failed and then passed.
    VerifyRetry,
    /// (c) a long exploration whose final successful path is short.
    Exploration,
}

/// Mechanical facts of one discovered pattern (text is rendered
/// from these — never from the final answer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredFacts {
    /// Pattern kind.
    pub kind: DiscoveredKind,
    /// Tool name that failed/retried (or `exploration` for (c)).
    pub tool: String,
    /// Shell program (basename) when the retry shape is a command.
    pub program: String,
    /// Sanitized success shape: flags/subcommand for shell calls,
    /// argument keys for other tools, the compressed tool chain
    /// for explorations. Carries no values by construction.
    pub shape: String,
    /// Failure class label: `usage error` / `non-zero exit` /
    /// `tool error`.
    pub fail_class: String,
}

struct Row<'a> {
    name: &'a str,
    arguments: &'a serde_json::Value,
    failed: bool,
    succeeded: bool,
    check_key: String,
    fail_class: &'static str,
}

/// Bounded plain-text rendering of a tool result for marker scans.
fn content_text(content: &serde_json::Value) -> String {
    let raw = match content {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    raw.chars().take(4_000).collect()
}

/// Usage-style failure markers (T32 pattern (a)): a result that
/// complains about missing/unknown flags is a failure even when
/// the envelope carries no error bit.
fn has_usage_failure_marker(content: &serde_json::Value) -> bool {
    let lower = content_text(content).to_ascii_lowercase();
    lower.contains("required flag")
        || lower.contains("missing required")
        || lower.contains("unknown flag")
        || lower.contains("unrecognized argument")
        || (lower.contains("usage") && (lower.contains("required") || lower.contains("error")))
}

/// Flatten the turn slice into resulted (call, verdict) rows.
fn turn_rows<'a>(history: &'a [Message]) -> Vec<Row<'a>> {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let slice = &history[start..];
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
    let mut rows = Vec::new();
    for message in slice {
        for part in &message.content {
            if let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
                && let Some((is_error, content)) = results.get(id)
            {
                let signal = subtraj_check_signal(*is_error, content);
                let usage_fail = has_usage_failure_marker(content);
                let programs = shell_check_programs(&arg_command(arguments));
                rows.push(Row {
                    name,
                    arguments,
                    failed: signal == Some(false) || usage_fail,
                    succeeded: signal != Some(false) && !usage_fail,
                    check_key: format!(
                        "{}|{}",
                        name.to_ascii_lowercase(),
                        programs.join(",")
                    ),
                    fail_class: fail_class_of(*is_error, content),
                });
            }
        }
    }
    rows
}

fn fail_class_of(is_error: bool, content: &serde_json::Value) -> &'static str {
    if has_usage_failure_marker(content) {
        return "usage error";
    }
    if subtraj_check_signal(is_error, content) == Some(false) {
        // Envelope verdicts: a numeric non-zero exit is distinct
        // from a dispatch-level tool error.
        let map = content.as_object();
        let exit = map
            .and_then(|m| m.get("exit_code"))
            .and_then(|v| v.as_i64());
        if exit.is_some_and(|code| code != 0) {
            return "non-zero exit";
        }
    }
    "tool error"
}

/// Sanitized success shape of one call (see [`DiscoveredFacts`]).
fn success_shape(name: &str, arguments: &serde_json::Value) -> String {
    let lower = name.to_ascii_lowercase();
    let shell_like =
        lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.");
    if shell_like {
        let command = arg_command(arguments);
        let mut tokens = command.split_whitespace();
        let program = tokens
            .next()
            .unwrap_or_default()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_owned();
        let mut parts: Vec<String> = vec![program.clone()];
        for tok in tokens {
            if let Some(flag) = tok.split('=').next().filter(|f| f.starts_with("--")) {
                let flag = flag.to_owned();
                if !parts.contains(&flag) && parts.len() < 4 {
                    parts.push(flag);
                }
            } else if parts.len() == 1
                && !tok.starts_with('-')
                && !tok.contains('/')
                && tok.chars().all(|c| c.is_ascii_alphabetic())
                && program
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                // A bare alphabetic subcommand word directly after
                // the program (`git status`, `cargo clippy`
                // shapes): structure, not a value. Quoted/code
                // tokens and file arguments are values — never
                // included (T32 guard: `python3 -c "…"` shapes).
                parts.push(tok.to_owned());
            }
        }
        return parts.join(" ");
    }
    let mut keys: Vec<String> = arguments
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys.truncate(6);
    keys.join(", ")
}

/// Detect the (at most three) discovered patterns in one finished
/// turn slice. Purely mechanical — no model judgment anywhere.
#[must_use]
pub(crate) fn detect_discovered(history: &[Message], cwd: &str) -> Vec<DiscoveredFacts> {
    let rows = turn_rows(history);
    let mut out: Vec<DiscoveredFacts> = Vec::new();
    // (b) verification failed then passed (same check identity).
    'verify: for (i, fail) in rows.iter().enumerate() {
        if !fail.failed
            || !crate::reflect::is_verification_call(fail.name, fail.arguments)
        {
            continue;
        }
        for pass in rows.iter().skip(i + 1) {
            if pass.succeeded
                && pass.check_key == fail.check_key
                && crate::reflect::is_verification_call(pass.name, pass.arguments)
            {
                let programs = shell_check_programs(&arg_command(fail.arguments));
                out.push(DiscoveredFacts {
                    kind: DiscoveredKind::VerifyRetry,
                    tool: fail.name.to_owned(),
                    program: programs.join(" "),
                    shape: success_shape(pass.name, pass.arguments),
                    fail_class: fail.fail_class.to_owned(),
                });
                break 'verify;
            }
        }
    }
    // (a) failed call, same tool/program succeeded with changed
    // arguments (verification calls belong to pattern (b)).
    'retry: for (i, fail) in rows.iter().enumerate() {
        if !fail.failed || crate::reflect::is_verification_call(fail.name, fail.arguments) {
            continue;
        }
        for ok in rows.iter().skip(i + 1) {
            if ok.succeeded
                && ok.name.eq_ignore_ascii_case(fail.name)
                && ok.arguments != fail.arguments
            {
                let command = arg_command(ok.arguments);
                let program = command
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                out.push(DiscoveredFacts {
                    kind: DiscoveredKind::FailedRetry,
                    tool: fail.name.to_owned(),
                    program,
                    shape: success_shape(ok.name, ok.arguments),
                    fail_class: fail.fail_class.to_owned(),
                });
                break 'retry;
            }
        }
    }
    // (c) long exploration compressed to a short final path.
    if rows.len() >= DISCOVERED_EXPLORATION_MIN_CALLS {
        let start = history
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap_or(0);
        let answered = history[start..].iter().rev().any(|m| {
            m.role == Role::Assistant && !m.plain_text().trim().is_empty()
        });
        if answered {
            let mut chain: Vec<String> = Vec::new();
            for row in rows.iter().filter(|r| r.succeeded) {
                let name = row.name.to_owned();
                if chain.last() != Some(&name) {
                    chain.push(name);
                }
            }
            let tail: Vec<String> = chain
                .iter()
                .rev()
                .take(3)
                .rev()
                .cloned()
                .collect();
            if tail.len() >= 2 {
                out.push(DiscoveredFacts {
                    kind: DiscoveredKind::Exploration,
                    tool: "exploration".to_owned(),
                    program: String::new(),
                    shape: tail.join(" -> "),
                    fail_class: "none".to_owned(),
                });
            }
            let _ = cwd;
        }
    }
    out
}

/// Deterministic "When <trigger>, <action>" template for one
/// fact (fake/offline path; also the live path's fallback when a
/// reflector draft fails a gate). Built only from sanitized
/// shapes — the final answer never enters.
#[must_use]
pub(crate) fn template_lesson(facts: &DiscoveredFacts) -> String {
    match facts.kind {
        DiscoveredKind::FailedRetry => {
            if facts.shape.is_empty() || facts.shape == facts.program {
                format!(
                    "When `{target}` fails ({cls}), retry it with changed arguments \
                     instead of repeating the failing form.",
                    target = if facts.program.is_empty() {
                        facts.tool.as_str()
                    } else {
                        facts.program.as_str()
                    },
                    cls = facts.fail_class,
                )
            } else if facts.program.is_empty() {
                format!(
                    "When `{tool}` fails ({cls}), retry it with changed arguments \
                     (keys: {shape}) instead of repeating the failing form.",
                    tool = facts.tool,
                    cls = facts.fail_class,
                    shape = facts.shape,
                )
            } else {
                format!(
                    "When `{prog}` fails ({cls}), retry it with changed arguments \
                     using `{shape}` instead of repeating the failing form.",
                    prog = facts.program,
                    cls = facts.fail_class,
                    shape = facts.shape,
                )
            }
        }
        DiscoveredKind::VerifyRetry => format!(
            "When the verification `{prog}` fails, fix the cause first and \
             re-run `{prog}` until it passes instead of repeating the same run.",
            prog = if facts.program.is_empty() {
                facts.shape.as_str()
            } else {
                facts.program.as_str()
            },
        ),
        DiscoveredKind::Exploration => format!(
            "When exploring this workspace takes many steps, follow the short \
             path `{shape}` directly instead of browsing broadly first.",
            shape = facts.shape,
        ),
    }
}

/// Page title of a web turn, extracted mechanically from tool
/// results in the slice (`<title>…</title>` or a `"title": "…"`
/// JSON field); empty when no result carries one.
fn title_from_history(history: &[Message]) -> String {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolResult { content, .. } = part {
                let text = content_text(content);
                if let Some(open) = text.to_ascii_lowercase().find("<title>") {
                    let after = &text[open + 7..];
                    if let Some(close) = after.to_ascii_lowercase().find("</title>") {
                        return after[..close].trim().chars().take(200).collect();
                    }
                }
                if let Some(idx) = text.find("\"title\"") {
                    let after = &text[idx + 7..];
                    if let Some(colon) = after.find(':')
                        && let Some(q1) = after[colon..].find('"')
                    {
                        let rest = &after[colon + q1 + 1..];
                        if let Some(q2) = rest.find('"') {
                            return rest[..q2].trim().chars().take(200).collect();
                        }
                    }
                }
            }
        }
    }
    String::new()
}

/// Scope for one fact: a web turn (path probe present and a
/// browser tool ran) scopes by the full web fingerprint
/// (path + title from the turn's own results); anything else
/// scopes by the turn-start workspace fingerprint (possibly
/// empty = global).
fn scope_for(
    structure: &TurnStructure,
    facts: &DiscoveredFacts,
    history: &[Message],
) -> String {
    if !structure.web_path_probe.is_empty() && facts.tool.starts_with("browser.") {
        let path_hash = structure
            .web_path_probe
            .strip_prefix("fpweb:")
            .unwrap_or_default();
        let title_hash = primecortex_memory::web_title_hash(&title_from_history(history));
        return format!("fpweb:{path_hash}:{title_hash}");
    }
    structure.workspace_scope.clone()
}

/// Live distillation: ONE provider call (≤400 tokens, the
/// reflector discipline) asking for a guarded "When …" lesson.
/// A `fake`-slug provider never gets called (template instead,
/// mirroring the Reflector's fake guard); any provider/parse/
/// guard failure falls back to the deterministic template.
async fn distill_live(
    facts: &DiscoveredFacts,
    provider: Option<&Arc<dyn Provider>>,
    history: &[Message],
) -> String {
    let template = template_lesson(facts);
    let Some(provider) = provider else {
        return template;
    };
    if provider.slug() == "fake" {
        return template;
    }
    let digest = crate::reflect::render_episode_digest(history);
    let req = primecortex_provider::CompletionRequest {
        system: "You write ONE reusable procedure lesson from a discovered path. \
                 Form: \"When <trigger condition>, <action>\". At most 400 characters. \
                 Never include task answer values (numbers, names, prices, codes), \
                 secrets, absolute paths, host names or ports. Quote only tool names, \
                 flag names and command shapes from the episode."
            .to_owned(),
        messages: vec![Message::user(format!(
            "Discovered pattern: kind={kind:?} tool={tool} program={program} \
             working shape={shape} failure was: {cls}. Episode digest:\n{digest}",
            kind = facts.kind,
            tool = facts.tool,
            program = facts.program,
            shape = facts.shape,
            cls = facts.fail_class,
        ))],
        tools: Vec::new(),
        reasoning_effort: String::new(),
        max_tokens: Some(400),
        response_format: None,
    };
    let mut raw = String::new();
    let Ok(mut stream) = provider.stream(req).await else {
        return template;
    };
    use futures::StreamExt as _;
    while let Some(event) = stream.next().await {
        match event {
            Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => raw.push_str(&t),
            Ok(_) => {}
            Err(_) => return template,
        }
    }
    let draft = raw.trim().trim_matches('"');
    draft.chars().take(600).collect()
}

/// Final answer text of the turn slice (the guard's value source).
fn final_answer_of(history: &[Message]) -> String {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    history[start..]
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(Message::plain_text)
        .unwrap_or_default()
}

/// Write discovered-procedure lessons for one cleanly finished
/// turn (T32 write path): detection → template/reflector draft →
/// guard → specificity → `upsert_lesson` under the turn-start
/// structure fingerprint, provenance `sub_trajectory`, trigger
/// `task_start` (so a matching next instance sees it in its
/// FIRST request). The instrument-edit refusal mirrors the other
/// lesson writers. Best effort throughout; returns how many
/// patterns were stored (a dedupe hit counts as stored).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_discovered_lessons(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    provider: Option<&Arc<dyn Provider>>,
    session_id: &str,
    cwd: &str,
    structure: &TurnStructure,
    history: &[Message],
    signal: &crate::reflect::TurnSignal,
) -> usize {
    if !lesson_store_mode.allows_writes()
        || !signal.finished_cleanly
        || signal.cancelled
        || signal.steps_exhausted
        || signal.loop_guard_stopped
        || signal.quiet_stop
    {
        return 0;
    }
    let Some(store) = profile_store else {
        return 0;
    };
    let facts = detect_discovered(history, cwd);
    if facts.is_empty() {
        return 0;
    }
    let mutating = episode_mutating_touched_paths(history, cwd);
    if mutating.iter().any(|p| path_is_test_or_verifier(p))
        && !prompt_explicitly_requests_tests(history)
    {
        return 0;
    }
    let final_answer = final_answer_of(history);
    let now = chrono::Utc::now().timestamp();
    let mut written = 0usize;
    for fact in &facts {
        let draft = distill_live(fact, provider, history).await;
        // Guard the draft; a refused draft (secret/answer leak)
        // falls back to the deterministic template, itself guarded.
        let text = super::discovered_guard::guard_discovered_text(&draft, &final_answer, cwd)
            .or_else(|| {
                super::discovered_guard::guard_discovered_text(
                    &template_lesson(fact),
                    &final_answer,
                    cwd,
                )
            });
        let Some(text) = text else {
            continue;
        };
        let scope_glob = scope_for(structure, fact, history);
        let verdict =
            primecortex_memory::lessons::check_lesson_specificity(&text, &scope_glob, None);
        if !verdict.passed {
            continue;
        }
        let mut lesson = primecortex_memory::Lesson::new(
            text,
            primecortex_memory::LessonProvenance::sub_trajectory(
                session_id.to_owned(),
                session_id.to_owned(),
                now,
            ),
        );
        lesson.scope_glob = scope_glob;
        lesson.trigger = primecortex_memory::LessonTrigger::TaskStart;
        if let Ok(guard) = store.lock()
            && guard.upsert_lesson(&lesson).is_ok()
        {
            written += 1;
        }
    }
    written
}

#[cfg(test)]
#[path = "discovered_tests.rs"]
mod tests;
