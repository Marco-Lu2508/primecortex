//! Mechanical detection of discovered-procedure patterns in one
//! finished turn slice (T32 patterns a/b/c). No model judgment
//! anywhere: verdicts come from tool-result envelopes and
//! usage-failure markers only.

use primecortex_types::Message;

use super::super::*;
use super::discovered_plumbing::{interface_keys, shell_interface_shape};
use super::discovered_shape::{is_script_check, program_token, subject_of_program, success_shape};
use super::subtraj::{arg_command, shell_check_programs, subtraj_check_signal};

/// Tool calls (resulted) needed before a long exploration counts
/// as exploration (pattern (c)).
pub(crate) const DISCOVERED_EXPLORATION_MIN_CALLS: usize = 6;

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
    /// Shell program as written (`./tool`, `python3`) when the
    /// retry shape is a command.
    pub program: String,
    /// Sanitized success shape: for pattern (a) the *changed*
    /// structure (added/changed flags with enumerated values);
    /// for (b) the full passing command; argument keys for
    /// non-shell tools; the compressed tool chain for (c).
    /// Carries no free values by construction.
    pub shape: String,
    /// Workspace-relative subject path the lesson is about
    /// (`tool`, `ci/test.sh`), empty when the triggering call
    /// names no workspace subject.
    pub subject: String,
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
pub(in crate::agent) fn content_text(content: &serde_json::Value) -> String {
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
                    check_key: format!("{}|{}", name.to_ascii_lowercase(), programs.join(",")),
                    fail_class: fail_class_of(*is_error, content),
                });
            }
        }
    }
    rows
}

/// Pattern-(b) verification identity: the reflect allowlist
/// plus script-style checks.
fn is_verify_call(name: &str, arguments: &serde_json::Value) -> bool {
    crate::reflect::is_verification_call(name, arguments)
        || is_script_check(&arg_command(arguments))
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

/// Detect the (at most three) discovered patterns in one finished
/// turn slice. Purely mechanical — no model judgment anywhere.
#[must_use]
pub(crate) fn detect_discovered(history: &[Message], cwd: &str) -> Vec<DiscoveredFacts> {
    let rows = turn_rows(history);
    let mut out: Vec<DiscoveredFacts> = Vec::new();
    // (b) verification failed then passed (same check identity).
    'verify: for (i, fail) in rows.iter().enumerate() {
        if !fail.failed || !is_verify_call(fail.name, fail.arguments) {
            continue;
        }
        for pass in rows.iter().skip(i + 1) {
            if pass.succeeded
                && pass.check_key == fail.check_key
                && is_verify_call(pass.name, pass.arguments)
            {
                let ok_command = arg_command(pass.arguments);
                let token = program_token(&ok_command);
                if token.starts_with('-')
                    || primecortex_memory::lesson_hygiene::command_item_problem(&token).is_some()
                {
                    continue;
                }
                out.push(DiscoveredFacts {
                    kind: DiscoveredKind::VerifyRetry,
                    tool: fail.name.to_owned(),
                    program: token.clone(),
                    shape: success_shape(pass.name, pass.arguments),
                    subject: subject_of_program(&token, cwd),
                    fail_class: fail.fail_class.to_owned(),
                });
                break 'verify;
            }
        }
    }
    // (a) failed call, same tool/program succeeded with changed
    // arguments (verification calls belong to pattern (b)).
    'retry: for (i, fail) in rows.iter().enumerate() {
        if !fail.failed || is_verify_call(fail.name, fail.arguments) {
            continue;
        }
        // T37 item 3: a bookkeeping-tool retry (memory/skill/
        // todo/reflection) teaches no workspace procedure.
        if primecortex_memory::lesson_hygiene::is_meta_tool_name(fail.name) {
            continue;
        }
        for ok in rows.iter().skip(i + 1) {
            if ok.succeeded
                && ok.name.eq_ignore_ascii_case(fail.name)
                && ok.arguments != fail.arguments
            {
                let ok_command = arg_command(ok.arguments);
                let fail_command = arg_command(fail.arguments);
                let token = program_token(&ok_command);
                let lower = ok.name.to_ascii_lowercase();
                let shell_like =
                    lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.");
                let (program, shape, subject) = if shell_like {
                    // T35 item 2: only a real interface change
                    // (flag/subcommand) teaches; plumbing-only
                    // shell retries keep searching.
                    let Some(shape) = shell_interface_shape(&fail_command, &ok_command) else {
                        continue;
                    };
                    (token.clone(), shape, subject_of_program(&token, cwd))
                } else {
                    // T35 item 2: plumbing keys and path-only
                    // normalizations teach nothing.
                    let keys = interface_keys(fail.arguments, ok.arguments, cwd);
                    if keys.is_empty() {
                        continue;
                    }
                    (String::new(), keys.join(", "), String::new())
                };
                out.push(DiscoveredFacts {
                    kind: DiscoveredKind::FailedRetry,
                    tool: fail.name.to_owned(),
                    program,
                    shape,
                    subject,
                    fail_class: fail.fail_class.to_owned(),
                });
                break 'retry;
            }
        }
    }
    // (c) long exploration compressed to a short final path.
    // T35 item 1: the path must name navigation structure
    // (browser link texts + path pattern, or workspace
    // files/commands) — tool names alone teach nothing.
    if rows.len() >= DISCOVERED_EXPLORATION_MIN_CALLS {
        let start = history
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap_or(0);
        let answered = history[start..]
            .iter()
            .rev()
            .any(|m| m.role == Role::Assistant && !m.plain_text().trim().is_empty());
        if answered
            && let Some((shape, tool)) = super::discovered_path::exploration_shape(history, cwd)
            // T37 item 3: never a meta-tool subject either.
            && !primecortex_memory::lesson_hygiene::is_meta_tool_name(&tool)
        {
            out.push(DiscoveredFacts {
                kind: DiscoveredKind::Exploration,
                tool,
                program: String::new(),
                shape,
                subject: String::new(),
                fail_class: "none".to_owned(),
            });
        }
    }
    out
}
