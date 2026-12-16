//! `repo.map` — cheap, read-only repo map / symbol index (masterplan 2.2).
//!
//! On-demand scan of a workspace subtree for Rust symbol definitions
//! (`fn`, `struct`, `enum`, `trait`, `type`, `const`, `static`, `mod`),
//! rendered as a compact, hard-capped text map so an agent can find
//! the right file/symbol before spending tokens reading whole files.
//!
//! Honesty note — extraction method: this is a deliberately cheap
//! LINE HEURISTIC, not a parser (no tree-sitter/rust-analyzer; adding
//! tree-sitter-ru would dwarf this tool). A line yields at most one
//! symbol: after stripping leading `#[...]` attributes and skipping
//! `//` comment lines, optional modifiers (`pub`, `pub(crate)`,
//! `async`, `unsafe`, `extern`, `default`, `const` before `fn`) may
//! precede a kind keyword followed by the symbol name. Known limits:
//! macro-generated items are missed; multi-line item heads are missed;
//! definitions inside block comments that do not start with `*`, or
//! inside string literals, can false-positive; `impl` blocks are not
//! listed (their methods are, when led by `fn`); `pub use` re-exports
//! are not listed; at most one symbol per line.
//!
//! Caps (watchdog, all hard): output text never exceeds the character
//! cap (parameter `max_tokens`, enforced conservatively AS characters
//! — roughly 4x stricter than real tokens, so it cannot be exceeded
//! under either accounting — default 2000); at most
//! [`MAX_RUST_FILES`] `.rs` files, [`MAX_FILE_BYTES`] per file and
//! [`MAX_TOTAL_SCAN_BYTES`] cumulative bytes are scanned per call.
//! Walking reuses the shared coarse `.gitignore`-aware walker and
//! additionally skips `target/` and `node_modules/` directories.

use super::path::{
    optional_string, optional_usize, relative_display, resolve_confined, workspace_root,
};
use super::walk::{WalkOptions, walk};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};

/// Default output cap in characters (the `max_tokens` default; the cap
/// is enforced as characters, see module docs).
const DEFAULT_CAP_CHARS: usize = 2000;
/// Watchdog: maximum `.rs` files read per call.
const MAX_RUST_FILES: usize = 2000;
/// Watchdog: raw walk entries considered before filtering to `.rs`.
const MAX_WALK_ENTRIES: usize = 10_000;
/// Watchdog: per-file size limit; larger `.rs` files are skipped.
const MAX_FILE_BYTES: u64 = 1_000_000;
/// Watchdog: cumulative bytes read per call.
const MAX_TOTAL_SCAN_BYTES: u64 = 16_000_000;

/// One extracted symbol definition.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Symbol {
    /// Workspace-relative file path (`/` separators).
    file: String,
    /// 1-based line number.
    line: usize,
    /// Kind keyword: `fn`, `struct`, `enum`, `trait`, `type`, `const`,
    /// `static` or `mod`.
    kind: &'static str,
    /// Symbol name.
    name: String,
    /// Whether the definition is `pub` (or `pub(...)`).
    is_pub: bool,
}

impl Symbol {
    /// `{file}:{line}: [pub ]{kind} {name}` display line.
    fn display_line(&self) -> String {
        let pub_part = if self.is_pub { "pub " } else { "" };
        format!(
            "{}:{}: {pub_part}{} {}",
            self.file, self.line, self.kind, self.name
        )
    }

    /// Case-insensitive substring match of `lower_query` (already
    /// lowercased) against symbol name or file path.
    fn matches_query(&self, lower_query: &str) -> bool {
        self.name.to_ascii_lowercase().contains(lower_query)
            || self.file.to_ascii_lowercase().contains(lower_query)
    }
}

/// Symbols found in one file, in path order.
#[derive(Debug, Clone)]
struct FileMap {
    /// Workspace-relative file path.
    rel: String,
    /// Extracted symbols, in line order.
    symbols: Vec<Symbol>,
}

/// Outcome of one watchdog-capped scan.
#[derive(Debug, Default)]
struct ScanOutcome {
    /// Per-file symbols in path order (only files actually read).
    files: Vec<FileMap>,
    /// Files successfully read and scanned.
    files_scanned: usize,
    /// `.rs` files that could not be read as UTF-8 text.
    unreadable_files: usize,
    /// `.rs` files skipped for exceeding the per-file size cap.
    skipped_large_files: usize,
    /// True when a watchdog cap cut the scan short.
    scan_truncated: bool,
}

/// Split one line into identifier/keyword tokens and single-character
/// symbol tokens. Double-quoted string contents are skipped (so
/// `extern "C" fn` tokenizes cleanly); raw strings and char literals
/// are not specially handled (documented heuristic limit).
fn tokenize_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            // Skip string literal contents (minimal escape handling).
            let mut escaped = false;
            for inner in chars.by_ref() {
                if escaped {
                    escaped = false;
                } else if inner == '\\' {
                    escaped = true;
                } else if inner == '"' {
                    break;
                }
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let mut ident = String::from(c);
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    ident.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(ident);
        } else if c.is_ascii_digit() {
            // Numbers are never symbol names or kinds; consume silently.
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    chars.next();
                } else {
                    break;
                }
            }
        } else if !c.is_whitespace() {
            tokens.push(c.to_string());
        }
    }
    tokens
}

/// Strip leading `#[...]` attribute groups from a trimmed line start.
fn strip_leading_attributes(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim_start();
        if let Some(rest) = trimmed.strip_prefix("#[") {
            match rest.find(']') {
                // SAFETY-UTF8: `end + 1` crosses the ASCII `]` found by
                // `find` on the same string.
                Some(end) => {
                    text = {
                        #[allow(clippy::string_slice)]
                        {
                            rest[end + 1..].trim_start()
                        }
                    }
                }
                None => return trimmed,
            }
        } else {
            return trimmed;
        }
    }
}

/// Extract at most one symbol from one source line (see module docs
/// for the heuristic and its limits).
fn symbol_from_line(rel: &str, line_no: usize, raw_line: &str) -> Option<Symbol> {
    let trimmed = raw_line.trim_start();
    // Comment/doc lines and block-comment interiors starting (after
    // trim) with `*` are not definitions.
    if trimmed.starts_with("//") || trimmed.starts_with('*') {
        return None;
    }
    let code = strip_leading_attributes(trimmed);
    if code.is_empty() || code.starts_with("//") {
        return None;
    }
    let tokens = tokenize_line(code);
    let mut i = 0usize;
    let mut is_pub = false;
    loop {
        match tokens.get(i).map(String::as_str) {
            Some("pub") => {
                is_pub = true;
                i += 1;
                // Skip a `pub(...)` group such as pub(crate).
                if tokens.get(i).map(String::as_str) == Some("(") {
                    let mut depth = 0usize;
                    while i < tokens.len() {
                        match tokens[i].as_str() {
                            "(" => depth += 1,
                            ")" => {
                                depth = depth.saturating_sub(1);
                                i += 1;
                                if depth == 0 {
                                    break;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                }
            }
            Some("async" | "unsafe" | "default" | "extern") => i += 1,
            // `const` is a modifier only directly before `fn`;
            // otherwise it is the `const` item kind itself.
            Some("const") if tokens.get(i + 1).map(String::as_str) == Some("fn") => i += 1,
            _ => break,
        }
    }
    let kind: &'static str = match tokens.get(i).map(String::as_str) {
        Some("fn") => "fn",
        Some("struct") => "struct",
        Some("enum") => "enum",
        Some("trait") => "trait",
        Some("type") => "type",
        Some("const") => "const",
        Some("static") => "static",
        Some("mod") => "mod",
        _ => return None,
    };
    let mut name_idx = i + 1;
    // Raw identifiers: r#name.
    if tokens.get(name_idx).map(String::as_str) == Some("r")
        && tokens.get(name_idx + 1).map(String::as_str) == Some("#")
    {
        name_idx += 2;
    }
    let name = tokens.get(name_idx)?;
    let first = name.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    Some(Symbol {
        file: rel.to_owned(),
        line: line_no,
        kind,
        name: name.clone(),
        is_pub,
    })
}

/// Extract all symbols of one file's content, in line order.
fn extract_symbols(rel: &str, content: &str) -> Vec<Symbol> {
    content
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| symbol_from_line(rel, idx + 1, line))
        .collect()
}

/// Whether a path relative to the scan root contains a skipped
/// directory component (`target`, `node_modules`).
fn has_skipped_component(rel: &Path) -> bool {
    rel.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name == "target" || name == "node_modules"
    })
}

/// Scan `root` (a directory, or a single `.rs` file when `single_file`)
/// under the watchdog caps documented at module level. Read-only.
fn scan_root(root: &Path, cwd_root: &Path, single_file: bool) -> ScanOutcome {
    let mut outcome = ScanOutcome::default();
    let candidates: Vec<PathBuf> = if single_file {
        vec![root.to_path_buf()]
    } else {
        let options = WalkOptions {
            skip_hidden: true,
            files_only: true,
            max_entries: MAX_WALK_ENTRIES,
        };
        walk(root, options)
            .into_iter()
            .map(|entry| entry.path)
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "rs")
                    && path
                        .strip_prefix(root)
                        .is_ok_and(|rel| !has_skipped_component(rel))
            })
            .collect()
    };
    let mut total_bytes: u64 = 0;
    for path in &candidates {
        if outcome.files_scanned >= MAX_RUST_FILES {
            outcome.scan_truncated = true;
            break;
        }
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_FILE_BYTES {
            outcome.skipped_large_files += 1;
            continue;
        }
        if total_bytes + size > MAX_TOTAL_SCAN_BYTES {
            outcome.scan_truncated = true;
            break;
        }
        total_bytes += size;
        let rel = relative_display(cwd_root, path);
        match std::fs::read_to_string(path) {
            Ok(content) => {
                let symbols = extract_symbols(&rel, &content);
                outcome.files.push(FileMap { rel, symbols });
                outcome.files_scanned += 1;
            }
            Err(_) => outcome.unreadable_files += 1,
        }
    }
    outcome
}

/// Apply the hard character cap: text at or under `cap_chars` is
/// returned unchanged; longer text is cut to a head window plus an
/// explicit elision marker naming the exact omitted count, such that
/// the result never exceeds `cap_chars` characters (for caps too
/// small to fit the full marker, a short marker is used; below that,
/// a plain cut). Returns `(text, was_cut)`.
fn apply_char_cap(text: &str, cap_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= cap_chars {
        return (text.to_owned(), false);
    }
    let make_marker = |omitted: usize, kept: usize| -> String {
        let full = format!(
            "\n[... repo.map truncated: {omitted} characters elided \
             (showing first {kept} of {total} chars; narrow with \
             query/path or raise max_tokens) ...]"
        );
        if full.chars().count() < cap_chars {
            full
        } else {
            format!("\n[... truncated {omitted} chars ...]")
        }
    };
    // Fixed-point: kept chars + marker chars must equal the cap.
    let mut kept = cap_chars.saturating_sub(80);
    for _ in 0..8 {
        let marker = make_marker(total - kept, kept);
        let marker_len = marker.chars().count();
        let new_kept = cap_chars.saturating_sub(marker_len);
        if new_kept == kept {
            break;
        }
        kept = new_kept;
    }
    let marker = make_marker(total.saturating_sub(kept), kept);
    if kept + marker.chars().count() > cap_chars {
        // Cap too small even for the short marker: plain hard cut.
        return (text.chars().take(cap_chars).collect(), true);
    }
    let head: String = text.chars().take(kept).collect();
    (format!("{head}{marker}"), true)
}

/// `repo.map` — cheap read-only Rust symbol index for a workspace.
pub struct RepoMapTool;

#[async_trait]
impl Tool for RepoMapTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "repo.map".to_owned(),
            description: "Cheap read-only repo map / symbol index for Rust workspaces (masterplan \
                 2.2). Scans .rs files on demand with a LINE HEURISTIC (no parser): lines led by \
                 optional pub/async/unsafe/const modifiers followed by fn/struct/enum/trait/type/\
                 const/static/mod NAME. Limits: macro-generated and multi-line-headed items are \
                 missed; string/block-comment interiors can false-positive; impl blocks and \
                 pub use re-exports are not listed; one symbol per line. Without `query`: \
                 overview (file/symbol counts, files ranked by pub-symbol count). With `query`: \
                 case-insensitive substring match on symbol name or file path, with file:line. \
                 Output hard-capped via `max_tokens` enforced conservatively as characters \
                 (default 2000, elision marker when cut). Watchdog caps: 2000 .rs files, \
                 1MB/file. Respects .gitignore coarsely; skips target/ and node_modules/."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative directory (default: workspace root) or single .rs file to map. Must exist; escapes are rejected."},
                    "query": {"type": "string", "description": "Case-insensitive substring filter on symbol name or file path (e.g. a type or function fragment). Omit for the ranked overview."},
                    "max_tokens": {"type": "integer", "minimum": 1, "description": "Hard output cap, enforced conservatively as characters (default 2000). Elision is marked, never silent."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path_arg = optional_string(&arguments, "path")?;
        let query_arg = optional_string(&arguments, "query")?;
        let max_tokens = optional_usize(&arguments, "max_tokens")?;
        if max_tokens == Some(0) {
            return Err(PrimeCortexError::InvalidInput(
                "argument `max_tokens` must be at least 1".to_owned(),
            ));
        }
        let cap_chars = max_tokens.unwrap_or(DEFAULT_CAP_CHARS);
        let query = query_arg
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_owned);

        let cwd_root = workspace_root(&ctx.cwd)?;
        let root = match &path_arg {
            Some(p) => resolve_confined(&ctx.cwd, p)?,
            None => cwd_root.clone(),
        };
        if !root.exists() {
            return Err(PrimeCortexError::NotFound(format!(
                "repo.map path does not exist: {}",
                path_arg.as_deref().unwrap_or(".")
            )));
        }
        let single_file = root.is_file();
        if single_file && !root.extension().is_some_and(|ext| ext == "rs") {
            return Err(PrimeCortexError::InvalidInput(format!(
                "repo.map only indexes .rs files, got: {}",
                relative_display(&cwd_root, &root)
            )));
        }
        if !single_file && !root.is_dir() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "repo.map path is neither directory nor file: {}",
                relative_display(&cwd_root, &root)
            )));
        }
        let root_display = relative_display(&cwd_root, &root);
        let scan = scan_root(&root, &cwd_root, single_file);
        let symbols_total: usize = scan.files.iter().map(|f| f.symbols.len()).sum();

        let mut notes: Vec<String> = Vec::new();
        if scan.scan_truncated {
            notes.push(format!(
                "(scan truncated by watchdog caps: max {MAX_RUST_FILES} rust files, \
                 {MAX_FILE_BYTES} bytes/file, {MAX_TOTAL_SCAN_BYTES} bytes total; \
                 narrow `path` to see the rest)"
            ));
        }
        if scan.unreadable_files > 0 {
            notes.push(format!(
                "({} .rs file(s) unreadable as UTF-8 and skipped)",
                scan.unreadable_files
            ));
        }
        if scan.skipped_large_files > 0 {
            notes.push(format!(
                "({} .rs file(s) over {MAX_FILE_BYTES} bytes skipped)",
                scan.skipped_large_files
            ));
        }

        let (text, symbols_matched) = if let Some(q) = &query {
            let lower = q.to_ascii_lowercase();
            let matched: Vec<&Symbol> = scan
                .files
                .iter()
                .flat_map(|f| f.symbols.iter())
                .filter(|s| s.matches_query(&lower))
                .collect();
            let count = matched.len();
            let mut out = format!(
                "repo.map query {q:?}: {count} matches of {symbols_total} symbols \
                 in {} files under {root_display} (line-heuristic scan)",
                scan.files_scanned
            );
            for note in &notes {
                out.push(' ');
                out.push_str(note);
            }
            if count == 0 {
                out.push_str("\n(no symbols match; try a shorter substring)");
            }
            for symbol in matched {
                out.push('\n');
                out.push_str(&symbol.display_line());
            }
            (out, count)
        } else {
            // Rank files by pub-symbol count (public surface first),
            // then total symbols, then path for determinism.
            let mut ranked: Vec<&FileMap> = scan.files.iter().collect();
            ranked.sort_by(|a, b| {
                let pub_a = a.symbols.iter().filter(|s| s.is_pub).count();
                let pub_b = b.symbols.iter().filter(|s| s.is_pub).count();
                pub_b
                    .cmp(&pub_a)
                    .then(b.symbols.len().cmp(&a.symbols.len()))
                    .then(a.rel.cmp(&b.rel))
            });
            let mut out = format!(
                "repo.map: {} rust files, {symbols_total} symbols under {root_display} \
                 (line-heuristic scan; pub marked; files ranked by pub-symbol count)",
                scan.files_scanned
            );
            for note in &notes {
                out.push(' ');
                out.push_str(note);
            }
            for file in ranked {
                out.push_str(&format!(
                    "\n## {} ({} symbols)",
                    file.rel,
                    file.symbols.len()
                ));
                for symbol in &file.symbols {
                    out.push_str("\n  ");
                    out.push_str(&symbol.display_line());
                }
            }
            if scan.files_scanned == 0 {
                out.push_str("\n(no .rs files found under this path)");
            }
            (out, symbols_total)
        };
        let (map, cap_truncated) = apply_char_cap(&text, cap_chars);
        let chars = map.chars().count();
        Ok(ToolOutput::ok(serde_json::json!({
            "path": root_display,
            "query": query,
            "map": map,
            "truncated": cap_truncated,
            "scan_truncated": scan.scan_truncated,
            "chars": chars,
            "cap_chars": cap_chars,
            "files_scanned": scan.files_scanned,
            "unreadable_files": scan.unreadable_files,
            "skipped_large_files": scan.skipped_large_files,
            "symbols_total": symbols_total,
            "symbols_matched": symbols_matched,
            "extraction": "line-heuristic v1 (no parser): optional pub/async/unsafe/extern/default/const-fn modifiers + fn/struct/enum/trait/type/const/static/mod NAME, one symbol per line; see tool description for limits",
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HarnessProfile, ToolContext, builtin_registry, profiled_registry};
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    /// Scratch fixture workspace with two Rust files at known lines.
    ///
    /// `src/lib.rs` (8 symbols):
    ///   2: pub mod util;  4: pub struct AlphaConfig
    ///   5: pub fn alpha_run  6: pub enum AlphaKind
    ///   7: pub trait AlphaTrait  8: fn helper_private
    ///   9: pub async fn fetch_alpha  10: pub const ALPHA_LIMIT
    /// `src/util.rs` (3 symbols):
    ///   1: pub fn util_parse  2: pub struct UtilParser  3: pub type UtilResult
    fn fixture_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-repomap-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).expect("fixture src dir");
        std::fs::write(
            src.join("lib.rs"),
            "//! fixture lib\n\
             pub mod util;\n\
             \n\
             pub struct AlphaConfig {\n\
             pub fn alpha_run() {}\n\
             pub enum AlphaKind { A, B }\n\
             pub trait AlphaTrait {}\n\
             fn helper_private() {}\n\
             pub async fn fetch_alpha() {}\n\
             pub const ALPHA_LIMIT: usize = 3;\n",
        )
        .expect("fixture lib.rs");
        std::fs::write(
            src.join("util.rs"),
            "pub fn util_parse(input: &str) -> usize { let _ = input; 1 }\n\
             pub struct UtilParser;\n\
             pub type UtilResult = Result<usize, ()>;\n",
        )
        .expect("fixture util.rs");
        dir.canonicalize().expect("canonical fixture dir")
    }

    fn ctx(cwd: &Path) -> ToolContext {
        ToolContext {
            cwd: cwd.to_string_lossy().into_owned(),
            session_id: "repo-map-test".into(),
        }
    }

    fn map_text(out: &ToolOutput) -> &str {
        out.content["map"].as_str().expect("map text field")
    }

    #[test]
    fn definition_is_read_only_repo_map() {
        let def = RepoMapTool.definition();
        assert_eq!(def.name, "repo.map");
        assert!(!def.mutates, "repo.map must be read-only");
        assert!(!def.requires_approval);
        // Limits are documented in the tool text, per task honesty rule.
        assert!(def.description.contains("HEURISTIC"), "limit documented");
        assert!(def.description.contains("missed"), "limits documented");
    }

    #[tokio::test]
    async fn overview_contains_expected_symbols_with_file_line() {
        let dir = fixture_workspace("overview");
        let out = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({}))
            .await
            .expect("repo.map overview must succeed");
        assert!(!out.is_error);
        let map = map_text(&out);
        for expected in [
            "src/lib.rs:2: pub mod util",
            "src/lib.rs:4: pub struct AlphaConfig",
            "src/lib.rs:5: pub fn alpha_run",
            "src/lib.rs:6: pub enum AlphaKind",
            "src/lib.rs:7: pub trait AlphaTrait",
            "src/lib.rs:8: fn helper_private",
            "src/lib.rs:9: pub fn fetch_alpha",
            "src/lib.rs:10: pub const ALPHA_LIMIT",
            "src/util.rs:1: pub fn util_parse",
            "src/util.rs:2: pub struct UtilParser",
            "src/util.rs:3: pub type UtilResult",
        ] {
            assert!(map.contains(expected), "missing {expected:?} in:\n{map}");
        }
        assert_eq!(out.content["files_scanned"], serde_json::json!(2));
        assert_eq!(out.content["symbols_total"], serde_json::json!(11));
        assert_eq!(out.content["symbols_matched"], serde_json::json!(11));
        assert_eq!(out.content["truncated"], serde_json::json!(false));
        // Default cap: 2000 characters.
        assert!(map.chars().count() <= 2000, "default cap exceeded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn query_filters_case_insensitively_on_name_and_path() {
        let dir = fixture_workspace("query");
        // By symbol-name substring, upper case against lower-case names.
        let out = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"query": "ALPHA"}))
            .await
            .expect("query run must succeed");
        let map = map_text(&out);
        assert!(map.contains("pub fn alpha_run"), "alpha fn: {map}");
        assert!(map.contains("AlphaConfig"), "config: {map}");
        assert!(map.contains("ALPHA_LIMIT"), "const: {map}");
        assert!(
            !map.contains("util_parse"),
            "util must be filtered out: {map}"
        );
        assert_eq!(out.content["symbols_matched"], serde_json::json!(6));

        // By file-path substring: matches every symbol in that file.
        let out = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"query": "util"}))
            .await
            .expect("path query must succeed");
        let map = map_text(&out);
        assert!(
            map.contains("src/util.rs:1: pub fn util_parse"),
            "path hit: {map}"
        );
        assert!(map.contains("src/lib.rs:2: pub mod util"), "mod hit: {map}");
        assert!(
            !map.contains("AlphaConfig"),
            "alpha must be filtered out: {map}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cap_is_never_exceeded_and_carries_marker() {
        let dir = fixture_workspace("cap");
        let out = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"max_tokens": 200}))
            .await
            .expect("capped run must succeed");
        let map = map_text(&out);
        assert!(
            map.chars().count() <= 200,
            "cap exceeded: {} chars",
            map.chars().count()
        );
        assert_eq!(out.content["truncated"], serde_json::json!(true));
        assert!(map.contains("truncated"), "elision marker present: {map}");
        assert!(
            map.contains("characters elided"),
            "exact count in marker: {map}"
        );
        assert_eq!(out.content["chars"], serde_json::json!(map.chars().count()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_and_nonexistent_paths_are_honest_errors() {
        let dir = fixture_workspace("errors");
        let err = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"path": ""}))
            .await
            .expect_err("empty path must fail");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "empty path: {err:?}"
        );
        let err = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"path": "does/not/exist"}))
            .await
            .expect_err("nonexistent path must fail");
        assert!(
            matches!(err, PrimeCortexError::NotFound(_)),
            "missing path: {err:?}"
        );
        let err = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"path": "../outside"}))
            .await
            .expect_err("escape must fail");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "escape: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn single_file_path_maps_only_that_file() {
        let dir = fixture_workspace("single");
        let out = RepoMapTool
            .run(&ctx(&dir), serde_json::json!({"path": "src/util.rs"}))
            .await
            .expect("single-file run must succeed");
        let map = map_text(&out);
        assert!(
            map.contains("src/util.rs:1: pub fn util_parse"),
            "hit: {map}"
        );
        assert!(!map.contains("AlphaConfig"), "other file excluded: {map}");
        assert_eq!(out.content["files_scanned"], serde_json::json!(1));
        assert_eq!(out.content["path"], serde_json::json!("src/util.rs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_offers_repo_map_read_only_in_rich_and_minimal() {
        let rich = builtin_registry();
        let def = rich
            .definitions()
            .iter()
            .find(|d| d.name == "repo.map")
            .expect("rich registry must offer repo.map")
            .clone();
        assert!(!def.mutates);
        let minimal = profiled_registry(&rich, HarnessProfile::Minimal);
        assert!(minimal.contains("repo.map"), "minimal must offer repo.map");
    }

    #[test]
    fn char_cap_helper_never_exceeds_cap() {
        let long = "x".repeat(5000);
        for cap in [200usize, 500, 2000] {
            let (cut, was_cut) = apply_char_cap(&long, cap);
            assert!(was_cut);
            assert!(cut.chars().count() <= cap, "cap {cap} exceeded");
            assert!(cut.contains("characters elided"), "marker for cap {cap}");
        }
        let (same, was_cut) = apply_char_cap("short", 2000);
        assert!(!was_cut);
        assert_eq!(same, "short");
    }
}
