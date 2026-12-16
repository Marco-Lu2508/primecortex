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

pub mod attachments;
pub(crate) mod browser_allowlist;
pub(crate) mod browser_allowlist_registry;
pub(crate) mod browser_cdp;
pub(crate) mod browser_cua;
pub(crate) mod browser_diag;
pub(crate) mod browser_guard;
pub(crate) mod browser_lang;
pub(crate) mod browser_proxy;
pub mod browser_session;
pub mod code_exec;
pub mod codemode;
pub(crate) mod computer;
pub mod diff_view;
pub mod edit;
pub mod enterprise_plugins;
pub mod fs;
pub mod fs_manage;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub mod harness_config;
pub mod image;
pub mod lsp;
pub(crate) mod media;
pub mod media_suite;
pub mod native_plugins;
pub(crate) mod path;
pub mod plugin_oauth;
pub mod proc;
pub mod programmatic;
pub mod pty_shell;
pub mod repo_map;
pub mod sandbox;
pub mod shell;
pub(crate) mod shell_verify;
pub mod todo;
pub mod voice;
pub(crate) mod walk;
pub mod web;
pub(crate) mod web_html;
pub(crate) mod web_http;
pub mod write;
pub(crate) mod write_preview;

// ---------------------------------------------------------------------------
// Tool-output shaping (masterplan 1.4): head+tail budgeting for large
// tool outputs plus structured shaping of Cargo/rustc JSON diagnostics.
// Shaping is presentation only: exit codes, `is_error` semantics and the
// tool-output schema are never altered by these helpers. Nothing is cut
// silently — every elision carries a marker with an exact count.

/// Priority head window for shaped tool output (characters).
///
/// Budget rule for one shaped stream (total cap
/// [`SHAPED_OUTPUT_MAX_CHARS`], *including* elide markers): the head
/// window is filled first (up to 4000 chars), then middle-extracted
/// error-signal lines with ±2 context lines, then the tail window
/// with whatever remains. Priority is therefore
/// **head > matches > tail**: under space pressure the tail shrinks
/// first (and the tail absorbs the marker overhead), match ranges
/// shrink next (last ranges first), and the head is only ever cut by
/// its own 4000-char window. 8000 chars ≈ 2000 tokens at the usual
/// ~4 chars/token for code/English — large enough to keep the actual
/// error context (head, matches) and the final verdict lines of a run
/// (tail, where cargo/test runners put their summary), small enough
/// that one loud tool cannot flood the context window.
pub(crate) const SHAPED_OUTPUT_HEAD_CHARS: usize = 4000;
/// Nominal tail window for shaped tool output (characters); the tail
/// yields to head/matches/markers under the total cap (see above).
pub(crate) const SHAPED_OUTPUT_TAIL_CHARS: usize = 4000;
/// Total cap for one shaped stream, elide markers included: the
/// rendered shaped text never exceeds this many characters.
pub(crate) const SHAPED_OUTPUT_MAX_CHARS: usize =
    SHAPED_OUTPUT_HEAD_CHARS + SHAPED_OUTPUT_TAIL_CHARS;
/// Context lines kept on each side of a middle-extracted match line.
pub(crate) const SHAPED_MATCH_CONTEXT_LINES: usize = 2;
/// Maximum number of `level == "error"` Cargo diagnostics shown after
/// shaping; further unique errors are elided and counted in the summary.
pub(crate) const MAX_CARGO_ERRORS_SHOWN: usize = 10;
/// Maximum number of non-error Cargo diagnostics (warning/note/help)
/// shown after shaping; further ones are elided and counted.
pub(crate) const MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN: usize = 10;

/// One line of the original text as a byte range `[start, end)`
/// (terminator included) plus its character count.
struct LineSpan {
    start: usize,
    end: usize,
    chars: usize,
}

fn line_spans(text: &str) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for part in text.split_inclusive('\n') {
        let end = start + part.len();
        spans.push(LineSpan {
            start,
            end,
            chars: part.chars().count(),
        });
        start = end;
    }
    spans
}

/// Byte offset just after the first `n` chars starting at `from`.
fn byte_after_chars(text: &str, from: usize, n: usize) -> usize {
    // SAFETY-UTF8: `from` is a boundary of `text` by construction
    // (line-span starts / 0), and `char_indices` yields boundaries.
    #[allow(clippy::string_slice)]
    match text[from..].char_indices().nth(n) {
        Some((i, _)) => from + i,
        None => text.len(),
    }
}

/// Does one lowercased alphanumeric token carry an error signal?
/// The token must *start* with a keyword (covers `panicked`,
/// `assertion`, `errors`) — a keyword buried inside a token
/// (`terror`, `parapanic`) does not match.
fn token_has_error_signal(token: &str) -> bool {
    ["error", "panic", "failed", "assert"]
        .iter()
        .any(|kw| token.starts_with(kw))
}

/// Middle extraction signal: a line containing `error`, `panic`,
/// `failed` or `assert` (case-insensitive) as a whole token or token
/// prefix. Tokens are maximal alphanumeric runs, so `_`, `-`, `:`,
/// `!`, … are separators: `assert_eq!`, `thread 'x' panicked at …`
/// and `FAILED:` all match, while `terror` does not.
fn line_contains_error_signal(line: &str) -> bool {
    let mut token = String::new();
    for ch in line.chars() {
        if ch.is_alphanumeric() {
            token.push(ch.to_ascii_lowercase());
        } else {
            if token_has_error_signal(&token) {
                return true;
            }
            token.clear();
        }
    }
    token_has_error_signal(&token)
}

/// Subtract already-included byte ranges from `range`.
fn subtract_range(range: (usize, usize), existing: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = vec![range];
    for &(s, e) in existing {
        let mut next = Vec::new();
        for (a, b) in out {
            if e <= a || s >= b {
                next.push((a, b));
            } else {
                if a < s {
                    next.push((a, s));
                }
                if e < b {
                    next.push((e, b));
                }
            }
        }
        out = next;
    }
    out.into_iter().filter(|(a, b)| a < b).collect()
}

/// Sort byte ranges and merge overlapping/adjacent ones.
fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for r in ranges {
        if let Some(last) = out.last_mut()
            && r.0 <= last.1
        {
            if r.1 > last.1 {
                last.1 = r.1;
            }
            continue;
        }
        out.push(r);
    }
    out
}

/// Pull `end` back to just after the last newline in `text[start..end]`
/// (keeps segments line-aligned); unchanged when there is no newline
/// (single over-long line, cut mid-line by character budget).
fn align_end_down_to_line(text: &str, start: usize, end: usize) -> usize {
    // SAFETY-UTF8: `start`/`end` are boundaries of `text` by
    // construction (line spans / char-budget cuts).
    #[allow(clippy::string_slice)]
    match text[start..end].rfind('\n') {
        Some(i) => start + i + 1,
        None => end,
    }
}

/// Push `start` forward to just after the next newline in
/// `text[start..seg_end]` (keeps segments line-aligned); unchanged
/// when the segment holds no newline (single over-long line).
fn align_start_up_to_line(text: &str, start: usize, seg_end: usize) -> usize {
    // SAFETY-UTF8: `start`/`seg_end` are boundaries of `text` by
    // construction (char-budget cuts / line spans).
    #[allow(clippy::string_slice)]
    match text[start..seg_end].find('\n') {
        Some(i) => start + i + 1,
        None => start,
    }
}

/// Render included byte-range segments of the original text joined by
/// elide markers. Each marker names the *exact* elided character and
/// line counts for its gap: characters are the gap's char count;
/// lines are the lines lying fully inside the gap (a line shown
/// partially — only possible for a single over-long line — is not
/// counted as elided).
fn render_shaped(
    text: &str,
    segments: &[(usize, usize)],
    lines: &[LineSpan],
    total_chars: usize,
) -> String {
    fn push_marker(
        out: &mut String,
        text: &str,
        gap: (usize, usize),
        lines: &[LineSpan],
        total_chars: usize,
    ) {
        // SAFETY-UTF8: gap ranges are built from line spans and
        // char-budget cuts, so both ends are boundaries of `text`.
        #[allow(clippy::string_slice)]
        let gap_chars = text[gap.0..gap.1].chars().count();
        let gap_lines = lines
            .iter()
            .filter(|l| l.start >= gap.0 && l.end <= gap.1)
            .count();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "[... truncated {gap_chars} characters elided ({gap_lines} lines elided; \
             of {total_chars} chars and {} lines total); expand by re-running \
             with a narrower command/filter, or redirect the full output to a \
             file in the workspace and read it back in slices ...]\n",
            lines.len()
        ));
    }

    let mut out = String::new();
    for (i, &(s, e)) in segments.iter().enumerate() {
        if i > 0 {
            push_marker(&mut out, text, (segments[i - 1].1, s), lines, total_chars);
        }
        // SAFETY-UTF8: segment ranges come from line spans and
        // char-budget cuts, so `s`/`e` are boundaries of `text`.
        #[allow(clippy::string_slice)]
        out.push_str(&text[s..e]);
    }
    // Trailing elision (e.g. matches flooded the whole budget so the
    // tail yielded entirely and the shown ranges are continuous):
    // never cut silently — the remainder gets its marker too.
    let last_end = segments.last().map(|s| s.1).unwrap_or(0);
    if last_end < text.len() {
        push_marker(&mut out, text, (last_end, text.len()), lines, total_chars);
    }
    out
}

/// Generic head+tail/middle output shaping with priority
/// **head > matches > tail** under the total cap
/// [`SHAPED_OUTPUT_MAX_CHARS`] (markers included, so the rendered
/// result never exceeds the cap):
///
/// 1. head: first lines up to [`SHAPED_OUTPUT_HEAD_CHARS`] chars;
/// 2. matches: lines carrying an error signal (see
///    [`line_contains_error_signal`]) plus ±[`SHAPED_MATCH_CONTEXT_LINES`]
///    context lines, merged and deduplicated against what is already
///    shown, in stream order, while the content budget lasts;
/// 3. tail: last lines with the remaining budget.
///
/// Afterwards the tail (then the last match ranges) shrink by the
/// marker overhead until the rendered text fits the total cap; the
/// head never shrinks below its window inside a multi-segment result.
/// Text at or under the cap is returned unchanged. Every elision
/// carries a marker with exact character and line counts. Returns
/// `(text, was_cut)`.
pub(crate) fn shape_tool_output(text: &str) -> (String, bool) {
    let lines = line_spans(text);
    let total_chars: usize = lines.iter().map(|l| l.chars).sum();
    if total_chars <= SHAPED_OUTPUT_MAX_CHARS {
        return (text.to_owned(), false);
    }

    // 1. Head: whole lines up to the head window; a single first line
    // longer than the window is cut mid-line at exactly the window.
    let mut head_end = 0usize;
    let mut head_chars = 0usize;
    for l in &lines {
        if head_chars + l.chars <= SHAPED_OUTPUT_HEAD_CHARS {
            head_chars += l.chars;
            head_end = l.end;
        } else {
            break;
        }
    }
    if head_end == 0 {
        head_end = byte_after_chars(text, 0, SHAPED_OUTPUT_HEAD_CHARS);
        head_chars = SHAPED_OUTPUT_HEAD_CHARS;
    }
    let mut segments: Vec<(usize, usize)> = vec![(0, head_end)];
    let mut content_chars = head_chars;

    // 2. Matches: error-signal lines ± context, merged into ranges.
    let mut match_ranges: Vec<(usize, usize)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        // SAFETY-UTF8: `[l.start, l.end)` is a `split_inclusive` line of
        // `text`, both ends boundaries by construction.
        #[allow(clippy::string_slice)]
        let line_text = &text[l.start..l.end];
        if line_contains_error_signal(line_text) {
            let s = i.saturating_sub(SHAPED_MATCH_CONTEXT_LINES);
            let e = (i + SHAPED_MATCH_CONTEXT_LINES).min(lines.len() - 1);
            if let Some(last) = match_ranges.last_mut()
                && s <= last.1 + 1
            {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
            match_ranges.push((s, e));
        }
    }
    'matches: for (rs, re) in match_ranges {
        let cand = (lines[rs].start, lines[re].end);
        for sub in subtract_range(cand, &segments) {
            // SAFETY-UTF8: `sub` ranges come from line spans and
            // char-budget cuts, so both ends are boundaries.
            #[allow(clippy::string_slice)]
            let sub_chars = text[sub.0..sub.1].chars().count();
            let remaining = SHAPED_OUTPUT_MAX_CHARS.saturating_sub(content_chars);
            if remaining == 0 {
                break 'matches;
            }
            if sub_chars <= remaining {
                segments.push(sub);
                content_chars += sub_chars;
            } else {
                let end = byte_after_chars(text, sub.0, remaining);
                let end = align_end_down_to_line(text, sub.0, end);
                if end > sub.0 {
                    // SAFETY-UTF8: boundaries by construction (above).
                    #[allow(clippy::string_slice)]
                    let kept = text[sub.0..end].chars().count();
                    content_chars += kept;
                    segments.push((sub.0, end));
                }
                break 'matches;
            }
        }
        segments = merge_ranges(segments);
    }

    // 3. Tail: last lines with whatever content budget remains
    // (already-shown ranges are subtracted, never duplicated).
    let remaining = SHAPED_OUTPUT_MAX_CHARS.saturating_sub(content_chars);
    if remaining > 0 {
        let mut cum = 0usize;
        let mut start_b = text.len();
        for l in lines.iter().rev() {
            if cum + l.chars <= remaining {
                cum += l.chars;
                start_b = l.start;
            } else {
                break;
            }
        }
        if cum == 0 {
            // Last line alone exceeds the remaining budget: cut it
            // mid-line at exactly `remaining` trailing chars.
            start_b = byte_after_chars(text, 0, total_chars - remaining);
        }
        for sub in subtract_range((start_b, text.len()), &segments) {
            segments.push(sub);
        }
        segments = merge_ranges(segments);
    }

    // Marker overhead comes out of the lowest-priority segments:
    // shrink from the front of the last segment (tail, then match
    // ranges) until the rendered text fits the total cap. With a
    // single continuous segment (match flood: shown ranges merge
    // into one and only the trailing marker remains), shrink its
    // end instead — the trailing elision is the lowest priority.
    let mut rendered = render_shaped(text, &segments, &lines, total_chars);
    let mut guard = 0usize;
    while rendered.chars().count() > SHAPED_OUTPUT_MAX_CHARS
        && !segments.is_empty()
        && guard < 10_000
    {
        guard += 1;
        let excess = rendered.chars().count() - SHAPED_OUTPUT_MAX_CHARS;
        if segments.len() > 1 {
            let idx = segments.len() - 1;
            let (s, e) = segments[idx];
            // SAFETY-UTF8: segment ranges are boundaries by construction.
            #[allow(clippy::string_slice)]
            let seg_chars = text[s..e].chars().count();
            if seg_chars <= excess {
                segments.pop();
            } else {
                let mut ns = byte_after_chars(text, s, excess);
                ns = align_start_up_to_line(text, ns, e);
                let prev_end = segments[idx - 1].1;
                if ns <= prev_end || ns >= e {
                    segments.pop();
                } else {
                    segments[idx].0 = ns;
                }
            }
        } else {
            let (s, e) = segments[0];
            // SAFETY-UTF8: segment ranges are boundaries by construction.
            #[allow(clippy::string_slice)]
            let seg_chars = text[s..e].chars().count();
            if seg_chars <= excess {
                segments.clear();
            } else {
                let keep = seg_chars - excess;
                let ne = byte_after_chars(text, s, keep);
                let ne = align_end_down_to_line(text, s, ne);
                if ne <= s {
                    segments.clear();
                } else {
                    segments[0].1 = ne;
                }
            }
        }
        segments = merge_ranges(segments);
        rendered = render_shaped(text, &segments, &lines, total_chars);
    }
    (rendered, true)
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
/// (modulo the generic head+tail/middle budget). When it does trigger:
///
/// - lines are parsed as JSON and only `reason == "compiler-message"`
///   payloads become diagnostics — no regex guessing on rendered text;
///   the JSON `level` is the truth for error vs. other, so a warning
///   promoted by a deny flag (rustc emits it with `level == "error"`)
///   counts and renders as an error even when the rendered text says
///   "warning";
/// - diagnostics are deduplicated by `(code, primary span)`, keeping
///   the first occurrence;
/// - shown diagnostics are ordered by their package's first appearance
///   in the JSON stream (Cargo builds dependencies before dependents,
///   so this is the dependency order as far as the JSON stream reveals
///   it — `compiler-message` carries no explicit dependency graph) and,
///   within a package, by first occurrence. Diagnostics whose package
///   never appears with a `package_id` fall back to their own first
///   occurrence position;
/// - at most [`MAX_CARGO_ERRORS_SHOWN`] errors and
///   [`MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN`] other diagnostics are shown
///   in that order; the rest are elided and counted;
/// - non-JSON lines are kept verbatim, in place; the sorted shown
///   diagnostics are emitted at the position of the first diagnostic
///   line;
/// - a summary line always names the shown/elided/duplicate counts
///   plus `+N more, M distinct codes` (N = all elided items including
///   duplicates, M = distinct non-empty codes among those elided
///   items; the total distinct-code count follows parenthetically),
///   so the shaping itself is never silent.
pub(crate) fn shape_cargo_diagnostics(text: &str) -> Option<CargoDiagnosticShaping> {
    use std::collections::{HashMap, HashSet};

    struct Diag {
        level: String,
        code: String,
        span_key: String,
        package_id: String,
        first_idx: usize,
        entry: String,
    }

    let lines: Vec<&str> = text.lines().collect();
    // Parse each line once; remember every package's first-appearance
    // index (build/dependency order as revealed by the stream).
    let mut parsed: Vec<Option<serde_json::Value>> = Vec::with_capacity(lines.len());
    let mut package_rank: HashMap<String, usize> = HashMap::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let value = if trimmed.starts_with('{') {
            serde_json::from_str::<serde_json::Value>(trimmed).ok()
        } else {
            None
        };
        if let Some(pid) = value
            .as_ref()
            .and_then(|v| v.get("package_id"))
            .and_then(serde_json::Value::as_str)
        {
            package_rank.entry(pid.to_owned()).or_insert(idx);
        }
        parsed.push(value);
    }

    let mut diags: Vec<Diag> = Vec::new();
    for (idx, value) in parsed.iter().enumerate() {
        let Some(v) = value else { continue };
        if v.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(message) = v.get("message") else {
            continue;
        };
        let Some(level) = message
            .get("level")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let (code, span_key, location) = cargo_diagnostic_parts(message);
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
        if let Some(help) = cargo_first_help(message) {
            entry.push_str(&format!(" [help: {help}]"));
        }
        diags.push(Diag {
            level,
            code,
            span_key,
            package_id: v
                .get("package_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            first_idx: idx,
            entry,
        });
    }

    if diags.is_empty() {
        return None;
    }
    let diag_lines: HashSet<usize> = diags.iter().map(|d| d.first_idx).collect();

    // Package/dependency order first (first appearance in the stream),
    // then first occurrence within the package. Packages without any
    // `package_id` appearance rank by the diagnostic's own position.
    diags.sort_by_key(|d| {
        (
            package_rank
                .get(&d.package_id)
                .copied()
                .unwrap_or(d.first_idx),
            d.first_idx,
        )
    });

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut shown_entries: Vec<String> = Vec::new();
    let mut errors_shown = 0usize;
    let mut errors_elided = 0usize;
    let mut other_shown = 0usize;
    let mut other_elided = 0usize;
    let mut duplicates = 0usize;
    let mut distinct_total: HashSet<String> = HashSet::new();
    let mut distinct_elided: HashSet<String> = HashSet::new();
    for d in &diags {
        if !seen.insert((d.code.clone(), d.span_key.clone())) {
            duplicates += 1;
            if !d.code.is_empty() {
                distinct_elided.insert(d.code.clone());
            }
            continue;
        }
        if !d.code.is_empty() {
            distinct_total.insert(d.code.clone());
        }
        let is_error = d.level == "error";
        let over_cap = (is_error && errors_shown >= MAX_CARGO_ERRORS_SHOWN)
            || (!is_error && other_shown >= MAX_CARGO_OTHER_DIAGNOSTICS_SHOWN);
        if over_cap {
            if is_error {
                errors_elided += 1;
            } else {
                other_elided += 1;
            }
            if !d.code.is_empty() {
                distinct_elided.insert(d.code.clone());
            }
            continue;
        }
        if is_error {
            errors_shown += 1;
        } else {
            other_shown += 1;
        }
        shown_entries.push(d.entry.clone());
    }

    // Non-diagnostic lines verbatim in place; the sorted shown
    // diagnostics replace the first diagnostic line, later diagnostic
    // lines (shown sorting, duplicates, elided) emit nothing there.
    let mut out_lines: Vec<String> = Vec::new();
    let mut emitted = false;
    for (idx, line) in lines.iter().enumerate() {
        if diag_lines.contains(&idx) {
            if !emitted {
                out_lines.extend(shown_entries.iter().cloned());
                emitted = true;
            }
            continue;
        }
        out_lines.push((*line).to_owned());
    }
    let total_elided = errors_elided + other_elided + duplicates;
    out_lines.push(format!(
        "[... cargo diagnostics shaped: showing {errors_shown} error(s) \
         ({errors_elided} elided by the {MAX_CARGO_ERRORS_SHOWN}-error cap) and \
         {other_shown} other diagnostic(s) ({other_elided} elided); \
         {duplicates} duplicate(s) removed by (code, span) dedup; \
         +{total_elided} more, {} distinct codes among elided \
         ({} distinct codes overall) ...]",
        distinct_elided.len(),
        distinct_total.len()
    ));
    Some(CargoDiagnosticShaping {
        text: out_lines.join("\n"),
        elided: total_elided,
    })
}

/// Shape one captured output stream: Cargo JSON diagnostics first (when
/// present), then the generic head/middle/tail budget as a safety net
/// for whatever remains. Returns `(text, was_elided_anywhere)`.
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
pub use browser_cua::BrowserCuaTool;
pub use browser_session::{
    BrowserCloseTool, BrowserEvalTool, BrowserFindTool, BrowserOpenProfileTool, BrowserOpenTool,
    BrowserRunTool, BrowserScreenshotTool, BrowserSnapshotTool, BrowserWaitTool,
};
pub use code_exec::CodeExecTool;
pub use codemode::{
    CodeModeExecuteTool, CodeModeSearchTool, register_codemode_tools,
    register_codemode_tools_with_gate,
};
pub use computer::{
    ComputerClickTool, ComputerScreenshotTool, ComputerTypeTool, ScreenshotBackend,
};
pub use diff_view::DiffViewTool;
pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use fs_manage::{FsDeleteTool, FsMoveTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use image::ImageReadTool;
pub use lsp::LspDiagnosticsTool;
pub use media::{ImageGenerateTool, VisionAnalyzeTool};
pub use programmatic::{BridgedProgrammaticTool, ProgrammaticTool, RlmSpawnBridge};
pub use pty_shell::{
    ShellKillTool, ShellListTool, ShellOpenTool, ShellReadTool, ShellWaitTool, ShellWriteTool,
};
pub use repo_map::RepoMapTool;
pub use sandbox::{SandboxBackend, SandboxOutput};
pub use shell::ShellRunTool;
pub use todo::TodoListTool;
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
        cargo_line_for_package(
            level,
            code,
            file,
            line_start,
            column_start,
            message,
            help,
            "fixture 0.1.0",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn cargo_line_for_package(
        level: &str,
        code: Option<&str>,
        file: &str,
        line_start: u64,
        column_start: u64,
        message: &str,
        help: Option<&str>,
        package_id: &str,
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
            "package_id": package_id,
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
        // Head wins its full window; the tail yields to the marker
        // overhead so the *total* (markers included) fits the cap.
        assert!(shaped.starts_with(&"H".repeat(SHAPED_OUTPUT_HEAD_CHARS)));
        assert!(
            shaped.ends_with('T'),
            "tail must survive (shrunk for markers)"
        );
        assert!(
            shaped.chars().count() <= SHAPED_OUTPUT_MAX_CHARS,
            "total cap incl. markers exceeded: {}",
            shaped.chars().count()
        );
        assert!(shaped.contains("characters elided"), "marker: {shaped}");
        assert!(shaped.contains("expand by re-running"), "expand hint");
        assert!(shaped.contains("of 15000 chars"));
        // Exactness: visible original chars + elided chars == total.
        let elided: usize = shaped
            .split("[... truncated ")
            .skip(1)
            .map(|rest| {
                rest.split_whitespace()
                    .next()
                    .expect("marker count")
                    .parse::<usize>()
                    .expect("marker count parses")
            })
            .sum();
        let visible = 15000 - elided;
        let tail_ts = shaped.matches('T').count();
        assert_eq!(visible, SHAPED_OUTPUT_HEAD_CHARS + tail_ts);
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

    /// ~50k-char log whose only panic sits at the 50% line offset —
    /// outside both the head and the tail windows.
    fn fifty_k_log_with_panic() -> String {
        let mut lines: Vec<String> = (0..1200)
            .map(|i| format!("info: step {i:04} completed without incident ok"))
            .collect();
        lines[598] = "before-panic-context marker line".to_owned();
        lines[599] = "thread 'main' panicked at src/main.rs:42:5: panic: explicit panic".to_owned();
        lines[600] = "after-panic-context marker line".to_owned();
        lines.join("\n")
    }

    #[test]
    fn panic_at_fifty_percent_of_50k_log_is_middle_extracted() {
        let text = fifty_k_log_with_panic();
        assert!(
            text.chars().count() > 50_000,
            "fixture must exceed 50k chars"
        );
        let (shaped, cut) = shape_stream_output(&text);
        assert!(cut);
        assert!(
            shaped.contains("panicked at src/main.rs:42:5: panic: explicit panic"),
            "panic line must be middle-extracted, got head/tail only:\n{shaped}"
        );
        // ± context lines travel with the match.
        assert!(shaped.contains("before-panic-context marker line"));
        assert!(shaped.contains("after-panic-context marker line"));
        // Head and tail still present.
        assert!(shaped.contains("info: step 0000 completed"));
        assert!(shaped.contains("info: step 1199 completed"));
        // Total cap (markers included) never exceeded.
        assert!(
            shaped.chars().count() <= SHAPED_OUTPUT_MAX_CHARS,
            "cap exceeded: {}",
            shaped.chars().count()
        );
        // Exact markers: elided chars/lines from the markers account
        // for everything not visible (segments stay line-aligned).
        let mut elided_chars = 0usize;
        let mut elided_lines = 0usize;
        for rest in shaped.split("[... truncated ").skip(1) {
            let mut it = rest.split_whitespace();
            elided_chars += it.next().expect("chars").parse::<usize>().expect("chars");
            // "... lines elided; ...": whitespace tokens are
            // [chars, characters, elided, (lines, lines, elided; ...]
            let nums: Vec<&str> = rest
                .split([' ', '('])
                .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
                .collect();
            elided_lines += nums[1].parse::<usize>().expect("lines");
        }
        let visible_lines: Vec<&str> = text
            .split_inclusive('\n')
            .filter(|l| shaped.contains(l))
            .collect();
        assert_eq!(
            visible_lines
                .iter()
                .map(|l| l.chars().count())
                .sum::<usize>()
                + elided_chars,
            text.chars().count(),
            "marker char counts must be exact"
        );
        assert_eq!(
            visible_lines.len() + elided_lines,
            text.split_inclusive('\n').count(),
            "marker line counts must be exact"
        );
    }

    #[test]
    fn overlapping_match_context_is_not_duplicated() {
        let mut lines: Vec<String> = (0..600)
            .map(|i| format!("info: filler {i:04} nothing to see here"))
            .collect();
        lines[300] = "error: first failure in widget".to_owned();
        lines[301] = "shared-context-line between failures".to_owned();
        lines[302] = "FAILED: second failure in widget".to_owned();
        let text = lines.join("\n");
        assert!(text.chars().count() > SHAPED_OUTPUT_MAX_CHARS);
        let (shaped, cut) = shape_stream_output(&text);
        assert!(cut);
        assert!(shaped.contains("error: first failure in widget"));
        assert!(shaped.contains("FAILED: second failure in widget"));
        assert_eq!(
            shaped
                .matches("shared-context-line between failures")
                .count(),
            1,
            "shared context must appear exactly once:\n{shaped}"
        );
        assert!(shaped.chars().count() <= SHAPED_OUTPUT_MAX_CHARS);
    }

    #[test]
    fn error_signal_matching_uses_token_boundaries_case_insensitive() {
        assert!(line_contains_error_signal("test result: FAILED. 3 passed"));
        assert!(line_contains_error_signal(
            "thread 'main' panicked at x.rs:1:1"
        ));
        assert!(line_contains_error_signal("PanIC in handler"));
        assert!(line_contains_error_signal(
            "assertion failed: left == right"
        ));
        assert!(line_contains_error_signal("error[E0308]: mismatched types"));
        assert!(!line_contains_error_signal(
            "the terror of parapanicked accounting"
        ));
        assert!(!line_contains_error_signal("all steps completed fine"));
    }

    #[test]
    fn terror_line_in_middle_is_not_extracted_but_panic_is() {
        let mut lines: Vec<String> = (0..600)
            .map(|i| format!("info: filler {i:04} nothing to see here"))
            .collect();
        lines[300] = "notes on terror, plain accounting".to_owned();
        lines[400] = "assert! exploded in the handler".to_owned();
        let text = lines.join("\n");
        let (shaped, cut) = shape_stream_output(&text);
        assert!(cut);
        assert!(shaped.contains("assert! exploded in the handler"));
        assert!(
            !shaped.contains("terror, plain accounting"),
            "token-internal keywords must not middle-extract:\n{shaped}"
        );
    }

    #[test]
    fn match_flood_never_exceeds_total_cap() {
        // Every line is a match: head wins, matches fill in order,
        // tail yields entirely; the cap (markers included) must hold.
        let text: Vec<String> = (0..2000)
            .map(|i| format!("error: failure number {i} with some padding text"))
            .collect();
        let text = text.join("\n");
        let (shaped, cut) = shape_tool_output(&text);
        assert!(cut);
        assert!(shaped.contains("error: failure number 0 "));
        assert!(shaped.contains("expand by re-running"));
        assert!(
            shaped.chars().count() <= SHAPED_OUTPUT_MAX_CHARS,
            "cap exceeded: {}",
            shaped.chars().count()
        );
    }

    #[test]
    fn cargo_diagnostics_sorted_by_package_then_first_occurrence() {
        // Dependency package appears (artifact) before the dependent
        // package in the stream, but its diagnostics interleave with
        // the dependent's in raw order. Sorted output must group by
        // package (dependency order), first-occurrence within a group.
        let artifact_dep = "{\"reason\":\"compiler-artifact\",\
            \"package_id\":\"dep-lib 0.2.0 (registry)\"}";
        let diag_a = cargo_line_for_package(
            "error",
            Some("EAAAA"),
            "src/main.rs",
            1,
            1,
            "dependent package error",
            None,
            "app 1.0.0",
        );
        let diag_dep1 = cargo_line_for_package(
            "error",
            Some("EBBBB"),
            "src/lib.rs",
            2,
            1,
            "dependency first error",
            None,
            "dep-lib 0.2.0 (registry)",
        );
        let diag_dep2 = cargo_line_for_package(
            "error",
            Some("EBBC2"),
            "src/lib.rs",
            3,
            1,
            "dependency second error",
            None,
            "dep-lib 0.2.0 (registry)",
        );
        let artifact_app = "{\"reason\":\"compiler-artifact\",\
            \"package_id\":\"app 1.0.0\"}";
        let text = format!("{artifact_dep}\n{diag_a}\n{diag_dep1}\n{artifact_app}\n{diag_dep2}\n");
        let shaped = shape_cargo_diagnostics(&text).expect("cargo lines must shape");
        let pos = |needle: &str| {
            shaped
                .text
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing:\n{}", shaped.text))
        };
        assert!(
            pos("dependency first error") < pos("dependency second error"),
            "first occurrence order within package:\n{}",
            shaped.text
        );
        assert!(
            pos("dependency second error") < pos("dependent package error"),
            "dependency package must sort before dependent:\n{}",
            shaped.text
        );
    }

    #[test]
    fn cargo_summary_names_distinct_codes_among_elided() {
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
        assert!(
            shaped.text.contains("+5 more, 5 distinct codes"),
            "summary must name +N more with distinct codes:\n{}",
            shaped.text
        );
        assert!(
            shaped.text.contains("15 distinct codes overall"),
            "summary must name overall distinct codes:\n{}",
            shaped.text
        );
        assert_eq!(shaped.elided, 5);
    }

    #[test]
    fn deny_promoted_warning_counts_as_error_by_json_level() {
        // rustc with -D warnings emits the lint with level "error"
        // while the rendered text still says "warning". The JSON
        // level is the truth: this must count/render as an error.
        let line = serde_json::json!({
            "reason": "compiler-message",
            "package_id": "fixture 0.1.0",
            "manifest_path": "/fixture/Cargo.toml",
            "target": {"kind": ["lib"], "crate_types": ["lib"], "name": "fixture", "src_path": "/fixture/src/lib.rs", "edition": "2024", "doc": true, "doctest": false, "test": true},
            "message": {
                "rendered": "warning: unused variable: `y`\n",
                "level": "error",
                "code": {"code": "unused_variables", "explanation": null},
                "message": "unused variable: `y`",
                "spans": [{
                    "file_name": "src/lib.rs", "line_start": 4, "line_end": 4,
                    "column_start": 9, "column_end": 10, "is_primary": true,
                    "text": [], "label": null, "suggested_replacement": null,
                    "suggestion_applicability": null, "expansion": null
                }],
                "children": [],
                "target": "fixture"
            }
        })
        .to_string();
        let shaped = shape_cargo_diagnostics(&line).expect("cargo line must shape");
        assert!(
            shaped
                .text
                .contains("error[unused_variables] src/lib.rs:4:9: unused variable: `y`"),
            "deny-promoted warning must render as error:\n{}",
            shaped.text
        );
        assert!(
            shaped.text.contains("showing 1 error(s) (0 elided"),
            "must count as error, not other:\n{}",
            shaped.text
        );
        assert!(
            shaped.text.contains("0 other diagnostic(s)"),
            "must not count as other diagnostic:\n{}",
            shaped.text
        );
    }
}
