//! Built-in tools: `fs.*`, `shell.run`, `git.*`, `web.*`.
//!
//! Phase 1 registers: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run`, `git.status`, `git.diff`, `git.log`.
//! `web.fetch` / `web.search` (SSRF-guarded static fetch, SearXNG
//! endpoint via `PRIMECORTEX_WEB_SEARCH_URL`), `browser.fetch` (real
//! JS rendering via local headless Chromium/CDP, honest `Unsupported`
//! without `PRIMECORTEX_CHROMIUM`), interactive PTY sessions
//! (`shell.open`/`write`/`read`/`kill`), `voice.transcribe`
//! (local whisper.cpp, honest `Unsupported` when unconfigured),
//! `voice.speak` (local espeak/piper/flite TTS, honest
//! `Unsupported` without a backend binary),
//! `image.read` (local image inspection + capped base64 preview),
//! `diff.view` (per-file read-only diff review), `repo.map`
//! (cheap read-only Rust symbol index, line-heuristic scan), `code.exec`
//! (probed built-in sandbox snippet execution) and `programmatic`
//! (RLM-style persistent python3 REPL, no sandbox promises),
//! `image.generate`/`vision.analyze` (operator-backend hooks only)
//! and `computer.screenshot`/`computer.click`/`computer.type`
//! (screenshot via operator template or auto-detected
//! grim/scrot/import; click/type via real `xdotool` when
//! `DISPLAY` + `xdotool` exist, honest `Unsupported` otherwise).

pub(crate) mod browser_cdp;
pub mod code_exec;
pub(crate) mod computer;
pub mod diff_view;
pub mod edit;
pub mod fs;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub mod image;
pub(crate) mod media;
pub(crate) mod path;
pub mod programmatic;
pub mod pty_shell;
pub mod repo_map;
pub mod shell;
pub mod voice;
pub(crate) mod walk;
pub mod web;
pub(crate) mod web_html;
pub(crate) mod web_http;
pub mod write;

// ---------------------------------------------------------------------------
// Tool-output shaping (masterplan 1.4): head+tail budgeting for large
// tool outputs plus structured shaping of Cargo/rustc JSON diagnostics.
// Shaping is presentation only: exit codes, `is_error` semantics and the
// tool-output schema are never altered by these helpers. Nothing is cut
// silently — every elision carries a marker with an exact count.

/// Visible head window for shaped tool output (characters).
///
/// 4000 head + 4000 tail ≈ 8000 visible characters per stream, roughly
/// 2000 tokens at the usual ~4 chars/token for code/English — large
/// enough to keep the actual error context (head) and the final verdict
/// lines of a run (tail, where cargo/test runners put their summary),
/// small enough that one loud tool cannot flood the context window.
pub(crate) const SHAPED_OUTPUT_HEAD_CHARS: usize = 4000;
/// Visible tail window for shaped tool output (characters).
pub(crate) const SHAPED_OUTPUT_TAIL_CHARS: usize = 4000;
/// Maximum number of `level == "error"` Cargo diagnostics shown after
/// shaping; further unique errors are elided and counted in the summary.
pub(crate) const MAX_CARGO_ERRORS_SHOWN: usize = 10;
/// Maximum number of non-error Cargo diagnostics (warning/note/help)
/// shown after shaping; further ones are elided and counted.
pub(crate) const MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN: usize = 10;

/// Head+tail truncation: text longer than `head_chars + tail_chars` is
/// cut to that head plus that tail, joined by an explicit marker naming
/// the exact elided character count and how to expand it. Text at or
/// under the cap is returned unchanged. Returns `(text, was_cut)`.
pub(crate) fn head_tail_shape(text: &str, head_chars: usize, tail_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= head_chars + tail_chars {
        return (text.to_owned(), false);
    }
    let head_text: String = text.chars().take(head_chars).collect();
    let tail_text: String = text.chars().skip(total - tail_chars).collect();
    let omitted = total - head_chars - tail_chars;
    (
        format!(
            "{head_text}\n[... truncated {omitted} characters elided \
             (showing first {head_chars} + last {tail_chars} of {total} chars); \
             expand by re-running with a narrower command/filter, or redirect \
             the full output to a file in the workspace and read it back in \
             slices ...]\n{tail_text}"
        ),
        true,
    )
}

/// Default head+tail shaping for one captured output stream
/// ([`SHAPED_OUTPUT_HEAD_CHARS`] + [`SHAPED_OUTPUT_TAIL_CHARS`]).
pub(crate) fn shape_tool_output(text: &str) -> (String, bool) {
    head_tail_shape(text, SHAPED_OUTPUT_HEAD_CHARS, SHAPED_OUTPUT_TAIL_CHARS)
}

/// Result of Cargo-diagnostic shaping: the compacted text plus the number
/// of individual items (diagnostics/duplicates) that were elided.
pub(crate) struct CargoDiagnosticShaping {
    /// Shaped, line-oriented diagnostic text with a summary line.
    pub text: String,
    /// Diagnostics elided by a cap plus duplicates removed.
    pub elided: usize,
}

/// Collapse whitespace runs (incl. newlines inside a diagnostic message)
/// so one diagnostic stays on one line.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract `(code, span-key, location)` from one parsed Cargo
/// `compiler-message` payload. Defensive by construction: missing or
/// mistyped fields degrade to empty markers, never to a panic and never
/// to regex guessing on human-readable text.
fn cargo_diagnostic_parts(message: &serde_json::Value) -> (String, String, String) {
    let code = match message.get("code") {
        Some(serde_json::Value::Object(map)) => map
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let spans = message
        .get("spans")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let primary = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(serde_json::Value::as_bool) == Some(true))
        .or_else(|| spans.first());
    let (span_key, location) = match primary {
        Some(span) => {
            let file = span
                .get("file_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let line = span
                .get("line_start")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let column = span
                .get("column_start")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let key = if file.is_empty() {
                String::new()
            } else {
                format!("{file}:{line}:{column}")
            };
            let loc = if file.is_empty() {
                String::new()
            } else if line > 0 && column > 0 {
                format!("{file}:{line}:{column}")
            } else if line > 0 {
                format!("{file}:{line}")
            } else {
                file
            };
            (key, loc)
        }
        None => (String::new(), String::new()),
    };
    (code, span_key, location)
}

/// First `help` child message of a Cargo diagnostic, whitespace-collapsed.
fn cargo_first_help(message: &serde_json::Value) -> Option<String> {
    let children = message
        .get("children")
        .and_then(serde_json::Value::as_array)?;
    let help = children
        .iter()
        .find(|child| child.get("level").and_then(serde_json::Value::as_str) == Some("help"))?;
    let text = collapse_whitespace(
        help.get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
    );
    if text.is_empty() { None } else { Some(text) }
}

/// Shape Cargo `--message-format=json` output into compact structured
/// lines: `{level}[{code}] {file}:{line}:{col}: {message} [help: …]`.
///
/// Returns `None` when the text contains no `compiler-message` JSON line
/// at all (plain text, Cargo artifact/build-script lines only, human
/// diagnostics) — the caller then passes the text through unchanged
/// (modulo the generic head+tail budget). When it does trigger:
///
/// - lines are parsed as JSON and only `reason == "compiler-message"`
///   payloads become diagnostics — no regex guessing on rendered text;
/// - diagnostics are deduplicated by `(code, primary span)`, keeping the
///   first occurrence;
/// - at most [`MAX_CARGO_ERRORS_SHOWN`] errors and
///   [`MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN`] other diagnostics are shown,
///   in original order; the rest are elided and counted;
/// - non-JSON lines are kept verbatim, in place;
/// - a summary line always names the shown/elided/duplicate counts, so
///   the shaping itself is never silent.
pub(crate) fn shape_cargo_diagnostics(text: &str) -> Option<CargoDiagnosticShaping> {
    use std::collections::HashSet;
    let mut out_lines: Vec<String> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut found = false;
    let mut errors_shown = 0usize;
    let mut errors_elided = 0usize;
    let mut other_shown = 0usize;
    let mut other_elided = 0usize;
    let mut duplicates = 0usize;

    for line in text.lines() {
        let trimmed = line.trim();
        let diagnostic = trimmed
            .strip_prefix('{')
            .and_then(|_| serde_json::from_str::<serde_json::Value>(trimmed).ok())
            .filter(|v| {
                v.get("reason").and_then(serde_json::Value::as_str) == Some("compiler-message")
            })
            .and_then(|v| v.get("message").cloned());
        let Some(message) = diagnostic else {
            out_lines.push(line.to_owned());
            continue;
        };
        let Some(level) = message
            .get("level")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        else {
            out_lines.push(line.to_owned());
            continue;
        };
        found = true;
        let (code, span_key, location) = cargo_diagnostic_parts(&message);
        if !seen.insert((code.clone(), span_key)) {
            duplicates += 1;
            continue;
        }
        let is_error = level == "error";
        if is_error && errors_shown >= MAX_CARGO_ERRORS_SHOWN {
            errors_elided += 1;
            continue;
        }
        if !is_error && other_shown >= MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN {
            other_elided += 1;
            continue;
        }
        if is_error {
            errors_shown += 1;
        } else {
            other_shown += 1;
        }
        let msg = collapse_whitespace(
            message
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        );
        let code_part = if code.is_empty() {
            String::new()
        } else {
            format!("[{code}]")
        };
        let mut entry = if location.is_empty() {
            format!("{level}{code_part}: {msg}")
        } else {
            format!("{level}{code_part} {location}: {msg}")
        };
        if let Some(help) = cargo_first_help(&message) {
            entry.push_str(&format!(" [help: {help}]"));
        }
        out_lines.push(entry);
    }

    if !found {
        return None;
    }
    out_lines.push(format!(
        "[... cargo diagnostics shaped: showing {errors_shown} error(s) \
         ({errors_elided} elided by the {MAX_CARGO_ERRORS_SHOWN}-error cap) and \
         {other_shown} other diagnostic(s) ({other_elided} elided); \
         {duplicates} duplicate(s) removed by (code, span) dedup ...]"
    ));
    Some(CargoDiagnosticShaping {
        text: out_lines.join("\n"),
        elided: errors_elided + other_elided + duplicates,
    })
}

/// Shape one captured output stream: Cargo JSON diagnostics first (when
/// present), then the generic head+tail budget as a safety net for
/// whatever remains. Returns `(text, was_elided_anywhere)`.
pub(crate) fn shape_stream_output(text: &str) -> (String, bool) {
    if let Some(cargo) = shape_cargo_diagnostics(text) {
        let (shaped, cut) = shape_tool_output(&cargo.text);
        return (shaped, cargo.elided > 0 || cut);
    }
    shape_tool_output(text)
}

// Re-exported for the security hook pipeline (primecortex-core): one
// secret-key definition shared by shell env scrubbing and redaction
// defaults, so the two policies can never drift apart.
pub use shell::{is_secret_key, scrubbed_env};

pub use browser_cdp::BrowserFetchTool;
pub use code_exec::CodeExecTool;
pub use computer::{
    ComputerClickTool, ComputerScreenshotTool, ComputerTypeTool, ScreenshotBackend,
};
pub use diff_view::DiffViewTool;
pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use image::ImageReadTool;
pub use media::{ImageGenerateTool, VisionAnalyzeTool};
pub use programmatic::ProgrammaticTool;
pub use pty_shell::{ShellKillTool, ShellOpenTool, ShellReadTool, ShellWriteTool};
pub use repo_map::RepoMapTool;
pub use shell::ShellRunTool;
pub use voice::{
    TtsBackend, VoiceSpeakTool, VoiceStatus, VoiceTranscribeTool, detect_tts_backend,
    detect_tts_backend_with, voice_status,
};
pub use web::{WebFetchTool, WebSearchTool};
pub use write::WriteFileTool;

#[cfg(test)]
mod shaping_tests {
    use super::*;

    /// One Cargo `--message-format=json` compiler-message line as a
    /// fixture string (no real cargo invocation needed).
    fn cargo_line(
        level: &str,
        code: Option<&str>,
        file: &str,
        line_start: u64,
        column_start: u64,
        message: &str,
        help: Option<&str>,
    ) -> String {
        let mut msg = serde_json::json!({
            "rendered": format!("{level}: {message}\n"),
            "level": level,
            "code": code.map(|c| serde_json::json!({"code": c, "explanation": null})),
            "message": message,
            "spans": [{
                "file_name": file,
                "line_start": line_start,
                "line_end": line_start,
                "column_start": column_start,
                "column_end": column_start + 1,
                "is_primary": true,
                "text": [],
                "label": null,
                "suggested_replacement": null,
                "suggestion_applicability": null,
                "expansion": null
            }],
            "children": [],
            "target": "fixture"
        });
        if let Some(help) = help {
            msg["children"] = serde_json::json!([{
                "rendered": null,
                "level": "help",
                "code": null,
                "message": help,
                "spans": [],
                "children": [],
                "target": "fixture"
            }]);
        }
        serde_json::json!({
            "reason": "compiler-message",
            "package_id": "fixture 0.1.0",
            "manifest_path": "/fixture/Cargo.toml",
            "target": {"kind": ["lib"], "crate_types": ["lib"], "name": "fixture", "src_path": "/fixture/src/lib.rs", "edition": "2024", "doc": true, "doctest": false, "test": true},
            "message": msg
        })
        .to_string()
    }

    #[test]
    fn plain_text_under_cap_is_unchanged() {
        let (shaped, cut) = shape_stream_output("hello\nworld\n");
        assert!(!cut);
        assert_eq!(shaped, "hello\nworld\n");
        assert!(shape_cargo_diagnostics("hello\nworld\n").is_none());
    }

    #[test]
    fn cargo_artifact_only_lines_do_not_trigger_shaping() {
        let text = "{\"reason\":\"compiler-artifact\",\"package_id\":\"x 0.1.0\"}\n\
                    {\"reason\":\"build-finished\",\"success\":true}\n";
        assert!(shape_cargo_diagnostics(text).is_none());
        let (shaped, cut) = shape_stream_output(text);
        assert!(!cut);
        assert_eq!(shaped, text);
    }

    #[test]
    fn large_text_gets_head_tail_with_exact_elide_count() {
        let mut text = "H".repeat(5000);
        text.push_str(&"M".repeat(5000));
        text.push_str(&"T".repeat(5000));
        let (shaped, cut) = shape_tool_output(&text);
        assert!(cut);
        assert!(shaped.starts_with(&"H".repeat(SHAPED_OUTPUT_HEAD_CHARS)));
        assert!(shaped.ends_with(&"T".repeat(SHAPED_OUTPUT_TAIL_CHARS)));
        // 15000 total - 8000 visible = 7000 elided, named in the marker.
        assert!(
            shaped.contains("truncated 7000 characters elided"),
            "marker: {}",
            &shaped[SHAPED_OUTPUT_HEAD_CHARS..SHAPED_OUTPUT_HEAD_CHARS + 200]
        );
        assert!(shaped.contains("expand by re-running"), "expand hint");
        // No silent cut: marker is the only place the count can come from.
        assert!(shaped.contains("of 15000 chars"));
    }

    #[test]
    fn cargo_fixture_shapes_to_compact_structured_lines() {
        let err1 = cargo_line(
            "error",
            Some("E0308"),
            "src/main.rs",
            10,
            5,
            "mismatched types: expected integer, found &str",
            Some("try converting the value"),
        );
        let warn = cargo_line(
            "warning",
            Some("unused_variable"),
            "src/lib.rs",
            3,
            9,
            "unused variable: `x`",
            None,
        );
        let text = format!("{err1}\n{warn}\n{err1}\n");
        let shaped = shape_cargo_diagnostics(&text).expect("cargo lines must shape");
        assert!(
            shaped.text.contains(
                "error[E0308] src/main.rs:10:5: mismatched types: expected integer, \
                 found &str [help: try converting the value]"
            ),
            "got:\n{}",
            shaped.text
        );
        assert!(
            shaped
                .text
                .contains("warning[unused_variable] src/lib.rs:3:9: unused variable: `x`"),
            "got:\n{}",
            shaped.text
        );
        // Duplicate (same code+span) removed exactly once, raw JSON gone.
        assert_eq!(shaped.text.matches("mismatched types").count(), 1);
        assert!(
            !shaped.text.contains("\"reason\""),
            "raw json must not leak"
        );
        assert_eq!(shaped.elided, 1, "one duplicate elided");
        assert!(
            shaped.text.contains("showing 1 error(s) (0 elided")
                && shaped.text.contains("1 duplicate(s) removed"),
            "summary line: {}",
            shaped.text
        );
    }

    #[test]
    fn cargo_errors_beyond_ten_are_elided_with_marker() {
        let mut lines = Vec::new();
        for i in 1..=15u64 {
            lines.push(cargo_line(
                "error",
                Some(&format!("E{i:04}")),
                "src/lib.rs",
                i,
                1,
                &format!("error number {i}"),
                None,
            ));
        }
        let text = lines.join("\n");
        let shaped = shape_cargo_diagnostics(&text).expect("cargo lines must shape");
        assert_eq!(
            shaped.text.matches("error[E").count(),
            MAX_CARGO_ERRORS_SHOWN,
            "got:\n{}",
            shaped.text
        );
        assert!(shaped.text.contains("error number 1"));
        assert!(shaped.text.contains("error number 10"));
        assert!(!shaped.text.contains("error number 11"));
        assert!(!shaped.text.contains("error number 15"));
        assert_eq!(shaped.elided, 5);
        assert!(
            shaped.text.contains("(5 elided by the 10-error cap)"),
            "summary: {}",
            shaped.text
        );
        // Via the stream entry point the elision is reported as a cut.
        let (_stream, cut) = shape_stream_output(&text);
        assert!(cut);
    }

    #[test]
    fn non_json_lines_survive_cargo_shaping_verbatim() {
        let line = cargo_line(
            "error",
            Some("E0425"),
            "src/lib.rs",
            7,
            2,
            "cannot find value",
            None,
        );
        let text = format!("warning: build started\n{line}\nerror: could not compile\n");
        let shaped = shape_cargo_diagnostics(&text).expect("cargo line must shape");
        assert!(shaped.text.contains("warning: build started"));
        assert!(
            shaped
                .text
                .contains("error[E0425] src/lib.rs:7:2: cannot find value")
        );
        assert!(shaped.text.contains("error: could not compile"));
    }
}
