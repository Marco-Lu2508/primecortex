//! Shared plumbing for the `primecortex` binary: data-dir resolution,
//! terminal approval prompts, session export/grep rendering and the
//! durable schedule file behind the orchestrate [`JobRegistry`].
//!
//! Everything here is deterministic and network-free so the CLI
//! integration tests can drive it against temp dirs with a fake
//! provider only.

use primecortex_core::{MediaPolicy, SessionStore};
use primecortex_db::db::Tx;
use primecortex_db::{Db, Durability, Options, TableDef};
use primecortex_orchestrate::schedule::registry::{Job, JobPayload, JobState};
use primecortex_orchestrate::{JobRegistry, JobStore, NewJob};
use primecortex_types::{ContentPart, Message, Role, Session};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Conservative auto-review approver (`--auto-review` /
/// `PRIMECORTEX_AUTO_REVIEW=1`): model verdicts may auto-allow
/// confirmed non-mutating tools only; everything else escalates.
pub mod auto_review;
/// Canonical command-path table of the binary (used by tests to
/// enumerate every subcommand; drift-checked against the bin
/// dispatcher's match arms).
pub mod command_paths;
/// Native chat gateways (`primecortex discord`, `slack`, `whatsapp`).
pub mod gateways;
/// Curated MCP server catalog, GitHub integration, and guided setup wizard.
pub mod integrations;
/// Telegram surface (`primecortex telegram`): long-poll gateway with
/// a mandatory chat-id allowlist, one agent turn per allowed message.
pub mod telegram;
/// Shared sink helper stripping transient base64 vision blobs
/// before session histories are persisted (E19).
pub mod transient_strip;
/// Interactive terminal UI (`primecortex tui`): pure state machine,
/// thin ratatui rendering, async runtime wiring. See `tui::state`.
pub mod tui;
pub use transient_strip::{strip_transient_vision_blobs, strip_vision_blob_from_value};
/// Scheduler slot leases + persisted heartbeat anchor (F5):
/// exactly-once firing of due slots across concurrent tickers.
pub mod schedule_lease;
/// Web surface (`primecortex web`): axum server with embedded UI,
/// session/chat SSE API and `/v1/*` OpenAI-compatible endpoints.
pub mod web;

/// File name of the SQLite session database inside the data dir.
pub const SESSION_DB_NAME: &str = "primecortex.chat.db";
/// File name of the SQLite memory database inside the data dir.
pub const MEMORY_DB_NAME: &str = "primecortex.memory.db";
/// Folder (inside the data dir) holding one `<name>/SKILL.md` per skill.
pub const SKILLS_DIR_NAME: &str = "skills";
/// Durable schedule snapshot inside the data dir.
pub const SCHEDULE_FILE_NAME: &str = "schedule.json";
/// CortexDB directory holding the schedule store in the data dir.
pub const SCHEDULE_DB_NAME: &str = "schedule.cdb";

/// Resolve the data dir: explicit `--data-dir` wins, then
/// `$PRIMECORTEX_DATA_DIR`, then `$XDG_DATA_HOME/primecortex`, then
/// (Windows) `%LOCALAPPDATA%/primecortex`, `%APPDATA%/primecortex`,
/// then `./primecortex-data`.
///
/// Pure with respect to `explicit` (the caller overrides with a flag);
/// environment reading is isolated in [`data_dir_from_env`] and
/// [`resolve_data_dir`]'s own env gather.
#[must_use]
pub fn resolve_data_dir(explicit: Option<&Path>, env_dir: Option<&Path>) -> PathBuf {
    fn env_nonempty_path(name: &str) -> Option<PathBuf> {
        match std::env::var_os(name) {
            Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
            _ => None,
        }
    }
    // Per-user app-data fallback is a Windows convention; on other
    // platforms LOCALAPPDATA/APPDATA are not consulted (CLI-29).
    #[cfg(windows)]
    let (local_appdata, appdata) = (
        env_nonempty_path("LOCALAPPDATA"),
        env_nonempty_path("APPDATA"),
    );
    #[cfg(not(windows))]
    let (local_appdata, appdata) = (None, None);
    resolve_data_dir_with(
        explicit,
        env_dir,
        env_nonempty_path("XDG_DATA_HOME"),
        local_appdata,
        appdata,
    )
}

/// Pure precedence core of [`resolve_data_dir`] (every input explicit,
/// so tests can drive the Windows fallback on any platform). Empty
/// paths are treated as absent at every level: an empty explicit
/// `--data-dir` must never silently mean the cwd (CLI-29).
#[must_use]
pub fn resolve_data_dir_with(
    explicit: Option<&Path>,
    env_dir: Option<&Path>,
    xdg_data_home: Option<PathBuf>,
    local_appdata: Option<PathBuf>,
    appdata: Option<PathBuf>,
) -> PathBuf {
    fn present(p: Option<&Path>) -> Option<PathBuf> {
        p.filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }
    fn present_owned(p: Option<PathBuf>) -> Option<PathBuf> {
        p.filter(|p| !p.as_os_str().is_empty())
    }
    if let Some(d) = present(explicit) {
        return d;
    }
    if let Some(d) = present(env_dir) {
        return d;
    }
    if let Some(base) = present_owned(xdg_data_home) {
        return base.join("primecortex");
    }
    if let Some(base) = present_owned(local_appdata) {
        return base.join("primecortex");
    }
    if let Some(base) = present_owned(appdata) {
        return base.join("primecortex");
    }
    PathBuf::from("./primecortex-data")
}

/// `$PRIMECORTEX_DATA_DIR` when set and non-empty.
#[must_use]
pub fn data_dir_from_env() -> Option<PathBuf> {
    match std::env::var_os("PRIMECORTEX_DATA_DIR") {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

/// Create `dir` (and parents) if missing.
pub fn ensure_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("create data dir {}: {e}", dir.display()))
}

/// Read one secret line from `reader` with terminal echo suppressed
/// when stdin is a TTY (CLI-19): provider keys, PATs, MCP tokens and
/// password prompts must not land in scrollback/transcripts. Raw
/// mode (crossterm) disables echo; input is read byte-wise until
/// Enter (CR/LF), Ctrl-D (EOF byte) or Ctrl-C (cancelled error).
/// Non-TTY stdin (pipes/tests) reads a plain line. The returned
/// line has its terminator stripped.
pub fn read_secret_line_from<R: std::io::BufRead + ?Sized>(
    reader: &mut R,
) -> std::io::Result<String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    crossterm::terminal::enable_raw_mode()?;
    let result = (|| {
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            if reader.read(&mut byte)? == 0 {
                break;
            }
            match byte[0] {
                b'\r' | b'\n' | 4 => break,
                3 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "secret input cancelled",
                    ));
                }
                127 | 8 => {
                    bytes.pop();
                }
                b => bytes.push(b),
            }
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })();
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!();
    result
}

/// Parse a `PRIMECORTEX_TRANSCRIPT_MEDIA` value into a media policy.
///
/// Unset, `strip`, and any invalid value fail closed to
/// [`MediaPolicy::Strip`] (invalid values also yield a warning
/// naming the offending value); only an explicit `keep` (ASCII
/// case-insensitive, surrounding whitespace ignored) retains media
/// bytes in stored transcripts.
#[must_use]
pub fn media_policy_from_value(value: Option<&str>) -> (MediaPolicy, Option<String>) {
    match value {
        None => (MediaPolicy::Strip, None),
        Some(raw) if raw.trim().eq_ignore_ascii_case("strip") => (MediaPolicy::Strip, None),
        Some(raw) if raw.trim().eq_ignore_ascii_case("keep") => (MediaPolicy::Keep, None),
        Some(raw) => (
            MediaPolicy::Strip,
            Some(format!(
                "invalid PRIMECORTEX_TRANSCRIPT_MEDIA value {raw:?}; \
                 falling back to strip (set keep to retain media bytes at rest)"
            )),
        ),
    }
}

/// Resolve a store path in `data_dir`: CLI layout wins when
/// present, else the bench layout (`memory.db`/`sessions.db`)
/// when it exists — inspection reads bench stores (T35 item 6).
fn existing_store_path(data_dir: &Path, preferred: &str, bench_layout: &str) -> PathBuf {
    let exists = |name: &str| {
        let plain = data_dir.join(name);
        plain.exists() || PathBuf::from(format!("{}.cdb", plain.display())).exists()
    };
    if exists(preferred) || !exists(bench_layout) {
        data_dir.join(preferred)
    } else {
        data_dir.join(bench_layout)
    }
}

/// Open (creating the parent dir first) the session store inside `data_dir`.
///
/// File-backed stores strip transcript media at rest by default
/// (E19): `PRIMECORTEX_TRANSCRIPT_MEDIA=keep` opts back into storing
/// media bytes; invalid values fail closed to strip with a stderr
/// warning (see [`media_policy_from_value`]).
pub fn open_session_store(data_dir: &Path) -> anyhow::Result<Arc<SessionStore>> {
    ensure_dir(data_dir)?;
    let env_value = std::env::var("PRIMECORTEX_TRANSCRIPT_MEDIA").ok();
    let (policy, warning) = media_policy_from_value(env_value.as_deref());
    if let Some(warning) = warning {
        eprintln!("warning: {warning}");
    }
    SessionStore::open(existing_store_path(
        data_dir,
        SESSION_DB_NAME,
        "sessions.db",
    ))
    .map(|store| Arc::new(store.with_media_policy(policy)))
    .map_err(|e| anyhow::anyhow!("open session store: {e}"))
}

/// Open (creating the parent dir first) the memory store inside `data_dir`.
pub fn open_memory_store(data_dir: &Path) -> anyhow::Result<primecortex_memory::MemoryStore> {
    ensure_dir(data_dir)?;
    primecortex_memory::MemoryStore::open(existing_store_path(
        data_dir,
        MEMORY_DB_NAME,
        "memory.db",
    ))
    .map_err(|e| anyhow::anyhow!("open memory store: {e}"))
}

/// The skills directory inside `data_dir`.
#[must_use]
pub fn skills_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(SKILLS_DIR_NAME)
}

/// Human label for a message role.
#[must_use]
pub const fn role_label(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// One line of a markdown transcript for a single message.
#[must_use]
pub fn message_markdown(message: &Message) -> String {
    let mut lines = vec![format!("### {}", role_label(message.role))];
    for part in &message.content {
        match part {
            ContentPart::Text { text } => lines.push(text.clone()),
            ContentPart::Thinking { text } => {
                lines.push(format!("_thinking: {text}_"));
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                lines.push(format!("- tool call `{name}` ({id}): {arguments}"));
            }
            ContentPart::ToolResult {
                tool_call_id,
                name,
                content,
                is_error,
            } => {
                let tag = if *is_error { "error" } else { "ok" };
                lines.push(format!(
                    "- tool result `{name}` ({tool_call_id}) [{tag}]: {content}"
                ));
            }
            ContentPart::Media {
                mime_type,
                filename,
                ..
            } => {
                lines.push(format!(
                    "- attachment `{}` ({mime_type})",
                    filename.as_deref().unwrap_or("media")
                ));
            }
            ContentPart::ThoughtSignature { .. } => {}
        }
    }
    lines.join("\n")
}

/// Render a full session as markdown.
#[must_use]
pub fn render_markdown(session: &Session, messages: &[Message]) -> String {
    let mut out = String::new();
    out.push_str("# PrimeCortex session\n\n");
    out.push_str(&format!("- id: {}\n", session.id));
    if let Some(title) = &session.title {
        out.push_str(&format!("- title: {title}\n"));
    }
    out.push_str(&format!("- provider: {}\n", session.provider));
    out.push_str(&format!("- model: {}\n", session.model));
    out.push_str(&format!("- cwd: {}\n", session.cwd));
    out.push_str(&format!("- state: {}\n\n", session.state.label()));
    for message in messages {
        out.push_str(&message_markdown(message));
        out.push_str("\n\n");
    }
    out
}

/// Render a session as JSONL: line 1 is the session envelope, then one
/// `Message` JSON per line.
#[must_use]
pub fn render_jsonl(session: &Session, messages: &[Message]) -> String {
    let mut out = String::new();
    if let Ok(line) = serde_json::to_string(&serde_json::json!({
        "session": session,
    })) {
        out.push_str(&line);
        out.push('\n');
    }
    for message in messages {
        if let Ok(line) = serde_json::to_string(message) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Render a session as one JSON document (`{session, messages}`).
/// `review_events` (W6 T45) lists the persisted independent-review
/// revision notes (system messages) so exports show which
/// critic rounds intervened; ok/skipped verdicts that caused no
/// revision live in trace/outcome surfaces, not the transcript.
#[must_use]
pub fn render_transcript_json(session: &Session, messages: &[Message]) -> String {
    let review_events: Vec<serde_json::Value> = messages
        .iter()
        .filter(|m| m.role == primecortex_types::Role::System)
        .map(|m| m.plain_text())
        .filter(|text| text.starts_with("[independent review]"))
        .map(|text| serde_json::json!({"type": "review", "note": text}))
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "session": session,
        "messages": messages,
        "review_events": review_events,
    }))
    .unwrap_or_default()
}

/// Plain-text haystack of a message for `sessions grep` (text + thinking +
/// tool-call names/arguments + tool-result payloads, lowercased by caller
/// when needed).
#[must_use]
pub fn message_search_text(message: &Message) -> String {
    let mut out = String::new();
    for part in &message.content {
        match part {
            ContentPart::Text { text } | ContentPart::Thinking { text } => {
                out.push_str(text);
                out.push('\n');
            }
            ContentPart::ToolCall {
                name, arguments, ..
            } => {
                out.push_str(name);
                out.push(' ');
                out.push_str(&arguments.to_string());
                out.push('\n');
            }
            ContentPart::ToolResult { name, content, .. } => {
                out.push_str(name);
                out.push(' ');
                out.push_str(&content.to_string());
                out.push('\n');
            }
            ContentPart::Media {
                mime_type,
                filename,
                ..
            } => {
                if let Some(name) = filename {
                    out.push_str(name);
                    out.push(' ');
                }
                out.push_str(mime_type);
                out.push('\n');
            }
            ContentPart::ThoughtSignature { .. } => {}
        }
    }
    out
}

/// One grep hit: session id + message index + role + one-line snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepHit {
    /// Owning session.
    pub session_id: String,
    /// A short emitted snippet of the session title, for display.
    pub title: String,
    /// Index of the message inside the transcript (0-based).
    pub index: usize,
    /// Role label of the matching message.
    pub role: &'static str,
    /// One-line snippet around the match.
    pub snippet: String,
}

/// Search every session transcript for `query` (case-insensitive substring
/// over [`message_search_text`]). Returns hits ordered by session (newest
/// first, as listed by the store) then message index.
pub fn grep_sessions(store: &SessionStore, query: &str) -> anyhow::Result<Vec<GrepHit>> {
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let sessions = store
        .list()
        .map_err(|e| anyhow::anyhow!("list sessions: {e}"))?;
    for session in &sessions {
        let (_, messages) = store
            .load(session.id)
            .map_err(|e| anyhow::anyhow!("load {}: {e}", session.id))?;
        let title = session.title.clone().unwrap_or_default();
        for (index, message) in messages.iter().enumerate() {
            let haystack = message_search_text(message);
            // FIXED (T50): `pos` came from the *lowercased* copy
            // (`to_lowercase` changes byte lengths, e.g. `İ`/`Ä`); use
            // the offset-preserving copy so indices index `haystack`.
            let lower = primecortex_types::text::offset_preserving_lowercase(&haystack);
            let Some(pos) = lower.find(&needle) else {
                continue;
            };
            // SAFETY-UTF8: `pos` is a boundary of `haystack` (found in
            // the offset-identical copy).
            #[allow(clippy::string_slice)]
            let before = &haystack[..pos];
            let start = before.rfind('\n').map_or(0, |i| i + 1);
            // SAFETY-UTF8: `pos` is a boundary (see above).
            #[allow(clippy::string_slice)]
            let from_pos = &haystack[pos..];
            let end = from_pos.find('\n').map_or(haystack.len(), |i| pos + i);
            // SAFETY-UTF8: `start`/`end` are line boundaries of `haystack`.
            #[allow(clippy::string_slice)]
            let snippet_slice = &haystack[start..end];
            hits.push(GrepHit {
                session_id: session.id.to_string(),
                title: title.clone(),
                index,
                role: role_label(message.role),
                snippet: snippet_slice.trim().to_owned(),
            });
        }
    }
    Ok(hits)
}

/// Formatting helper for gated-tool approval: `tool + compact args`.
#[must_use]
pub fn approval_prompt(tool: &str, arguments: &serde_json::Value) -> String {
    match arguments.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => format!("Run gated tool {tool} with command {command:?}? [y/N] "),
        None => format!("Run gated tool {tool} with arguments {arguments}? [y/N] "),
    }
}

/// Read one line from `input` and decide approval: only `y`/`yes`
/// (case-insensitive, trimmed) approve; everything else (including EOF)
/// denies — the safe default for a terminal prompt.
pub fn parse_approval_answer(line: Option<&str>) -> bool {
    match line {
        Some(text) => {
            let t = text.trim().to_lowercase();
            t == "y" || t == "yes"
        }
        None => false,
    }
}

/// One terminal approval answer, including the T17A "always"
/// choice (save an exact-args rule for this identical call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    /// Allow this one call only.
    Yes,
    /// Allow and save an exact-args rule so the identical call
    /// needs no prompt next time.
    Always,
    /// Deny (the default for anything unrecognized, including EOF).
    No,
}

/// Parse a terminal approval line into [`ApprovalAnswer`]:
/// `y`/`yes` allow once, `a`/`always` allow and remember, every
/// other input (including EOF) denies.
#[must_use]
pub fn parse_approval_answer_ext(line: Option<&str>) -> ApprovalAnswer {
    match line {
        Some(text) => match text.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => ApprovalAnswer::Yes,
            "a" | "always" => ApprovalAnswer::Always,
            _ => ApprovalAnswer::No,
        },
        None => ApprovalAnswer::No,
    }
}

/// [`approval_prompt`] variant offering the `always` choice.
/// Used only by [`terminal_approver_with_remember`], where a
/// data dir exists to save the exact-args rule into.
#[must_use]
pub fn approval_prompt_with_always(tool: &str, arguments: &serde_json::Value) -> String {
    match arguments.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => format!("Run gated tool {tool} with command {command:?}? [y/N/always] "),
        None => format!("Run gated tool {tool} with arguments {arguments}? [y/N/always] "),
    }
}

/// Save an exact-args `Allow` rule for `(tool, arguments)` into
/// the operator ruleset at `<data_dir>/rules.toml` and persist
/// it atomically. Only the data-dir file is read or written —
/// workspace rules are never loaded into the set being saved, so
/// a cloned repository can never gain an approval through this
/// path. Re-saving an identical rule is a no-op.
pub fn remember_exact_approval(
    data_dir: &Path,
    tool: &str,
    arguments: &serde_json::Value,
) -> anyhow::Result<()> {
    use primecortex_core::rules::{PolicyRule, PolicyRuleSet};
    let path = PolicyRuleSet::data_dir_rules_path(data_dir);
    let existing = if path.is_file() {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
        PolicyRuleSet::from_toml(&text)
            .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?
    } else {
        PolicyRuleSet::default()
    };
    let rule = PolicyRule::exact_args_for(tool, arguments);
    if existing.rules.contains(&rule) {
        return Ok(());
    }
    let next = existing.append_rule(rule);
    next.save_to_data_dir(data_dir)
        .map_err(|e| anyhow::anyhow!("save {}: {e}", path.display()))
}

/// Terminal approver: prompt on stderr (so stdout stays clean for
/// `run` output), read one line from stdin, approve on `y`/`yes` only.
/// EOF denies. Sync by design: the agent loop invokes it inline.
#[must_use]
pub fn terminal_approver() -> primecortex_core::agent::Approver {
    Arc::new(|tool: &str, arguments: &serde_json::Value| {
        use std::io::Write;
        eprint!("{}", approval_prompt(tool, arguments));
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => false,
            Ok(_) => parse_approval_answer(Some(&line)),
        }
    })
}

/// Terminal approver offering `[y/N/always]`: `always` allows
/// this call AND saves an exact-args rule via
/// [`remember_exact_approval`] (data-dir `rules.toml` only). A
/// save failure is reported on stderr but never turns an
/// explicit `always` answer into a denial of this call.
#[must_use]
pub fn terminal_approver_with_remember(data_dir: PathBuf) -> primecortex_core::agent::Approver {
    Arc::new(move |tool: &str, arguments: &serde_json::Value| {
        use std::io::Write;
        eprint!("{}", approval_prompt_with_always(tool, arguments));
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let answer = match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => ApprovalAnswer::No,
            Ok(_) => parse_approval_answer_ext(Some(&line)),
        };
        match answer {
            ApprovalAnswer::Yes => true,
            ApprovalAnswer::Always => {
                if let Err(e) = remember_exact_approval(&data_dir, tool, arguments) {
                    eprintln!("primecortex: WARN could not save always-allow rule for {tool}: {e}");
                }
                true
            }
            ApprovalAnswer::No => false,
        }
    })
}

/// Approver that always allows (explicit `--approve-all` opt-in).
#[must_use]
pub fn approve_all_approver() -> primecortex_core::agent::Approver {
    Arc::new(|_tool: &str, _arguments: &serde_json::Value| true)
}

/// Approver that always denies (default when stdin is not a terminal and
/// `--approve-all` was not given, and for `--deny-gated`).
#[must_use]
pub fn deny_all_approver() -> primecortex_core::agent::Approver {
    Arc::new(|_tool: &str, _arguments: &serde_json::Value| false)
}

/// Minimal stdin-tty probe without extra dependencies: `isatty(2)` via
/// libc-less approach is unavailable, so we use the presence of a
/// controlling terminal heuristic — `/dev/tty` openable. Falls back to
/// `false` (deny) when there is no tty.
#[must_use]
pub fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

// ---------------------------------------------------------------------------
// Durable schedule file (schedule.json) behind JobRegistry + file JobStore.
// The orchestrate JobRegistry is in-memory by design; the CLI persists a
// JSON snapshot of its jobs so `schedule list/next` survives restarts.
// ---------------------------------------------------------------------------

/// One persisted job run (mirror of the orchestrate RunRecord).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRun {
    started_at: String,
    finished_at: Option<String>,
    outcome: String,
    summary: String,
    duration_ms: Option<u64>,
}

/// One persisted job (mirror of the in-memory Job, serializable fields).
/// `last_run`/`runs` are additive (`#[serde(default)]`) so schedule.json
/// files written before run-history persistence still load.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedJob {
    id: String,
    label: String,
    expression: String,
    zone: String,
    prompt: String,
    cwd: Option<String>,
    context_from: Option<String>,
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    runs: Vec<PersistedRun>,
    /// Creation instant (RFC3339), additive: legacy rows without
    /// it get load time once (stored on migration), then it
    /// survives restarts unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
}

impl PersistedJob {
    fn from_job(job: &Job) -> Self {
        Self {
            id: job.id.clone(),
            label: job.label.clone(),
            expression: job.expression.clone(),
            zone: job.zone.clone(),
            prompt: job.payload.prompt.clone(),
            cwd: job.payload.cwd.clone(),
            context_from: job.payload.context_from.clone(),
            paused: job.is_paused(),
            last_run: None,
            status: None,
            runs: Vec::new(),
            created_at: Some(job.created_at.to_rfc3339()),
        }
    }

    #[must_use]
    fn with_runs(mut self, runs: Vec<PersistedRun>) -> Self {
        if let Some(last) = runs.last() {
            self.last_run = Some(last.started_at.clone());
            self.status = Some(last.outcome.clone());
        }
        self.runs = runs;
        self
    }
}

fn outcome_label(outcome: primecortex_orchestrate::RunOutcomeKind) -> &'static str {
    match outcome {
        primecortex_orchestrate::RunOutcomeKind::Success => "success",
        primecortex_orchestrate::RunOutcomeKind::Failed => "failed",
        primecortex_orchestrate::RunOutcomeKind::Cancelled => "cancelled",
    }
}

fn outcome_from_label(text: &str) -> primecortex_orchestrate::RunOutcomeKind {
    match text {
        "failed" => primecortex_orchestrate::RunOutcomeKind::Failed,
        "cancelled" => primecortex_orchestrate::RunOutcomeKind::Cancelled,
        _ => primecortex_orchestrate::RunOutcomeKind::Success,
    }
}

impl PersistedRun {
    fn from_record(run: &primecortex_orchestrate::RunRecord) -> Self {
        Self {
            started_at: run.started_at.to_rfc3339(),
            finished_at: run.finished_at.map(|t| t.to_rfc3339()),
            outcome: outcome_label(run.outcome).to_owned(),
            summary: run.summary.clone(),
            duration_ms: run.duration_ms,
        }
    }

    fn to_record(&self, job_id: &str) -> primecortex_orchestrate::RunRecord {
        primecortex_orchestrate::RunRecord {
            job_id: job_id.to_owned(),
            started_at: parse_ts(&self.started_at),
            finished_at: self.finished_at.as_deref().map(parse_ts),
            outcome: outcome_from_label(&self.outcome),
            summary: self.summary.clone(),
            duration_ms: self.duration_ms,
        }
    }
}

fn parse_ts(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(|_| chrono::Utc::now())
}

impl PersistedJob {
    fn to_new_job(&self) -> NewJob {
        let mut new = NewJob::new(
            self.label.clone(),
            self.expression.clone(),
            self.zone.clone(),
            self.prompt.clone(),
        );
        new.cwd = self.cwd.clone();
        new.context_from = self.context_from.clone();
        new
    }
}

/// Run a write closure that reports `ScheduleError`s: the closure
/// error aborts the transaction via a sentinel CortexDB error and
/// is handed back unchanged.
fn write_schedule<T>(
    db: &Db,
    f: impl FnOnce(&mut Tx<'_>) -> primecortex_orchestrate::ScheduleResult<T>,
) -> primecortex_orchestrate::ScheduleResult<T> {
    use primecortex_orchestrate::ScheduleError;
    let aborted: std::cell::RefCell<Option<ScheduleError>> = std::cell::RefCell::new(None);
    let result = db.write(|tx| match f(tx) {
        Ok(value) => Ok(value),
        Err(e) => {
            *aborted.borrow_mut() = Some(e);
            Err(primecortex_db::Error::Codec(
                "schedule transaction aborted".to_owned(),
            ))
        }
    });
    match result {
        Ok(value) => Ok(value),
        Err(e) => match aborted.into_inner() {
            Some(user_err) => Err(user_err),
            None => Err(ScheduleError::Job(format!(
                "schedule store (cortexdb): {e}"
            ))),
        },
    }
}

fn schedule_db_err(e: primecortex_db::Error) -> primecortex_orchestrate::ScheduleError {
    primecortex_orchestrate::ScheduleError::Job(format!("schedule store (cortexdb): {e}"))
}

/// CortexDB dir for a schedule legacy path (`schedule.json` ->
/// `schedule.cdb`; other paths get `.cdb` appended).
fn schedule_cdb_dir(path: &Path) -> PathBuf {
    let text = path.display().to_string();
    match text.strip_suffix(".json") {
        Some(stripped) => PathBuf::from(format!("{stripped}.cdb")),
        None => PathBuf::from(format!("{text}.cdb")),
    }
}

/// `chmod 0700` the db dir where supported (best-effort).
fn chmod_schedule_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// First free `<path>.pre-cortexdb.bak` (`.1`, `.2`, …) path.
fn free_schedule_backup_path(path: &Path) -> PathBuf {
    let first = PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
    if !first.exists() {
        return first;
    }
    for n in 1.. {
        let candidate = PathBuf::from(format!("{}.pre-cortexdb.bak.{n}", path.display()));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Copy `src` to `dst` and `sync_all` the backup file. On Unix the
/// new file is created with mode `0600` before any byte is written
/// (the backup holds the full schedule; no window at legacy mode).
fn copy_and_sync_schedule(src: &Path, dst: &Path) -> anyhow::Result<()> {
    use std::io::Write as _;
    let bytes = std::fs::read(src)
        .map_err(|e| anyhow::anyhow!("back up {} to {}: {e}", src.display(), dst.display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(dst)
        .map_err(|e| anyhow::anyhow!("create backup {}: {e}", dst.display()))?;
    file.write_all(&bytes)
        .map_err(|e| anyhow::anyhow!("write backup {}: {e}", dst.display()))?;
    file.sync_all()
        .map_err(|e| anyhow::anyhow!("sync backup {}: {e}", dst.display()))?;
    Ok(())
}

/// Rename the legacy file onto its backup path, tightening the
/// legacy file's mode to `0600` (Unix) first so the resulting
/// backup never sits at the legacy mode.
fn finish_schedule_rename(legacy_path: &Path, backup: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(legacy_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(legacy_path, backup)
}

/// Migration marker row (`__migration` table of the schedule db).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScheduleMarker {
    source_header: String,
    phase: String,
    counts: std::collections::BTreeMap<String, usize>,
}

fn read_schedule_marker(db: &Db) -> anyhow::Result<Option<ScheduleMarker>> {
    match db.get("__migration", b"migration") {
        Ok(Some(bytes)) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Ok(None) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("{e}")),
    }
}

fn write_schedule_marker(db: &Db, marker: &ScheduleMarker) -> anyhow::Result<()> {
    db.write(|tx| tx.put_json("__migration", b"migration", marker))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Open (or create) the schedule db for legacy `path`, migrating a
/// `schedule.json` snapshot when required (same backup / marker /
/// batched-copy / verify / rename algorithm as the session and
/// memory stores; rollback = restore the `.pre-cortexdb.bak` plus
/// the previous binary).
fn open_schedule_db(path: &Path) -> anyhow::Result<Db> {
    let cdb_dir = schedule_cdb_dir(path);
    let cdb_existed = cdb_dir.exists();
    let db = Db::open(&cdb_dir, Options::default().durability(Durability::Normal))
        .map_err(|e| anyhow::anyhow!("open schedule db {}: {e}", cdb_dir.display()))?;
    db.define(TableDef::new("jobs"))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    db.define(TableDef::new("meta"))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    chmod_schedule_dir(&cdb_dir);
    let marker = read_schedule_marker(&db)?;
    let legacy_exists = path.is_file();
    let copying = marker.as_ref().is_some_and(|m| m.phase == "copying");
    if legacy_exists && (copying || marker.is_none()) {
        migrate_schedule_json(&db, path)?;
        return Ok(db);
    }
    if legacy_exists {
        eprintln!(
            "schedule: leftover legacy file {} left untouched (cortexdb at {} is authoritative)",
            path.display(),
            cdb_dir.display()
        );
    }
    if !cdb_existed && marker.is_none() {
        write_schedule_marker(
            &db,
            &ScheduleMarker {
                source_header: "none".to_owned(),
                phase: "done".to_owned(),
                counts: std::collections::BTreeMap::new(),
            },
        )?;
    }
    Ok(db)
}

/// Migrate one `schedule.json` (JSON array of `PersistedJob`) into db.
fn migrate_schedule_json(db: &Db, path: &Path) -> anyhow::Result<()> {
    let backup = free_schedule_backup_path(path);
    copy_and_sync_schedule(path, &backup)?;
    let bytes = std::fs::read(path).map_err(|e| {
        anyhow::anyhow!(
            "read schedule {} (backup preserved at {}): {e}",
            path.display(),
            backup.display()
        )
    })?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        // A 0-byte/whitespace-only file holds no data: back it up
        // like any legacy file and start the fresh db (only
        // non-empty unparseable content fails closed).
        eprintln!(
            "schedule: legacy file {} is empty; backed up to {} and a fresh cortexdb store started",
            path.display(),
            backup.display()
        );
        write_schedule_marker(
            db,
            &ScheduleMarker {
                source_header: "empty".to_owned(),
                phase: "done".to_owned(),
                counts: std::collections::BTreeMap::new(),
            },
        )?;
        let _ = finish_schedule_rename(path, &backup);
        return Ok(());
    }
    if bytes.starts_with(b"SQLite format 3\0") {
        // E4: no SQLite importer exists. Fail closed like
        // corrupt legacy input instead of silently discarding
        // the schedule behind a fresh empty store: the backup
        // copy above preserves the bytes and the original file
        // stays in place for the operator to decide.
        return Err(anyhow::anyhow!(
            "schedule: legacy SQLite file {} is not imported (no SQLite importer); \
             backup preserved at {}; refusing to start fresh over existing data — \
             move the file aside to start an empty store",
            path.display(),
            backup.display()
        ));
    }
    let text = String::from_utf8(bytes.clone()).map_err(|e| {
        anyhow::anyhow!(
            "parse schedule {} (backup preserved at {}): {e}",
            path.display(),
            backup.display()
        )
    })?;
    let persisted: Vec<PersistedJob> = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "parse schedule {} (backup preserved at {}): {e}",
            path.display(),
            backup.display()
        )
    })?;
    let mut counts = std::collections::BTreeMap::new();
    counts.insert("jobs".to_owned(), persisted.len());
    write_schedule_marker(
        db,
        &ScheduleMarker {
            source_header: "json".to_owned(),
            phase: "copying".to_owned(),
            counts: counts.clone(),
        },
    )?;
    let rows: Vec<(Vec<u8>, Vec<u8>)> = persisted
        .iter()
        .map(|row| {
            let runs = rotate_runs(
                row.runs.clone(),
                primecortex_orchestrate::DEFAULT_MAX_RUNS_PER_JOB,
            );
            let mut migrated = PersistedJob {
                runs: Vec::new(),
                ..row.clone()
            }
            .with_runs(runs);
            if migrated.created_at.is_none() {
                // Legacy job without the field: load time once,
                // stored now so later restarts keep it identical.
                migrated.created_at = Some(chrono::Utc::now().to_rfc3339());
            }
            Ok((row.id.as_bytes().to_vec(), serde_json::to_vec(&migrated)?))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    for batch in rows.chunks(5_000) {
        let batch: Vec<(Vec<u8>, Vec<u8>)> = batch.to_vec();
        db.write(|tx| {
            for (key, value) in &batch {
                tx.put("jobs", key, value)?;
            }
            Ok(())
        })
        .map_err(|e| anyhow::anyhow!("schedule migration copy: {e}"))?;
    }
    let actual = db
        .count_prefix("jobs", b"")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if actual != persisted.len() {
        return Err(anyhow::anyhow!(
            "schedule migration verification failed: jobs count {actual} != legacy {}; legacy file {} left in place, backup preserved at {}",
            persisted.len(),
            path.display(),
            backup.display()
        ));
    }
    if let (Some(first), Some(last)) = (persisted.first(), persisted.last()) {
        for row in [first, last] {
            let found = db
                .get("jobs", row.id.as_bytes())
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .ok_or_else(|| anyhow::anyhow!("missing migrated job {}", row.id))?;
            let decoded: PersistedJob = serde_json::from_slice(&found)?;
            if decoded.id != row.id {
                return Err(anyhow::anyhow!(
                    "schedule migration verification failed: job {} spot mismatch",
                    row.id
                ));
            }
        }
    }
    write_schedule_marker(
        db,
        &ScheduleMarker {
            source_header: "json".to_owned(),
            phase: "done".to_owned(),
            counts,
        },
    )?;
    if let Err(e) = finish_schedule_rename(path, &backup) {
        eprintln!(
            "schedule: migration done but renaming {} onto {} failed: {e}",
            path.display(),
            backup.display()
        );
    }
    Ok(())
}

/// CortexDB-backed [`JobStore`]: jobs at `<data_dir>/schedule.cdb`
/// (`jobs` + `meta` tables). Each mutation is one transaction under
/// the db file lock, so two processes updating jobs concurrently
/// lose nothing. A legacy `schedule.json` migrates on first load.
pub struct FileJobStore {
    db: Db,
    /// Legacy `schedule.json` path (migration source / diagnostics).
    path: PathBuf,
}

impl FileJobStore {
    /// Load the store for legacy `path` (missing file = empty store;
    /// the db lives next to it as `schedule.cdb`).
    pub fn load(path: &Path) -> anyhow::Result<Arc<Self>> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
        }
        let db = open_schedule_db(path)?;
        Ok(Arc::new(Self {
            db,
            path: path.to_path_buf(),
        }))
    }

    /// Legacy `schedule.json` path this store migrated from.
    pub fn legacy_path(&self) -> &Path {
        &self.path
    }

    /// Persisted ticker cursor (`meta/previous_tick`, RFC3339), if any.
    pub fn previous_tick(&self) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        match self.db.get("meta", b"previous_tick") {
            Ok(Some(bytes)) => {
                let text: String = serde_json::from_slice(&bytes)?;
                let parsed = chrono::DateTime::parse_from_rfc3339(&text)
                    .map_err(|e| anyhow::anyhow!("previous_tick parse: {e}"))?;
                Ok(Some(parsed.with_timezone(&chrono::Utc)))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        }
    }

    /// Persist the ticker cursor in one transaction.
    pub fn set_previous_tick(&self, tick: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        self.db
            .write(|tx| tx.put_json("meta", b"previous_tick", &tick.to_rfc3339()))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }
}

/// Persisted slice window: keep only the newest `limit` runs of a job
/// (oldest dropped). Applied on migration and on every run-history
/// mutation, so a stored history never exceeds the bound.
fn rotate_runs(mut runs: Vec<PersistedRun>, limit: usize) -> Vec<PersistedRun> {
    let excess = runs.len().saturating_sub(limit);
    if excess > 0 {
        runs.drain(..excess);
    }
    runs
}

fn row_to_job(row: &PersistedJob) -> anyhow::Result<Job> {
    let new = row.to_new_job();
    let schedule = primecortex_orchestrate::CronSchedule::parse(&new.expression)
        .map_err(|e| anyhow::anyhow!("bad cron {:?}: {e}", new.expression))?;
    let tz = primecortex_orchestrate::schedule::cron::parse_zone(&new.zone)
        .map_err(|e| anyhow::anyhow!("bad zone {:?}: {e}", new.zone))?;
    Ok(Job {
        id: row.id.clone(),
        label: row.label.clone(),
        expression: schedule.expression().to_owned(),
        zone: tz.name().to_owned(),
        schedule,
        tz,
        payload: JobPayload {
            prompt: row.prompt.clone(),
            cwd: row.cwd.clone(),
            context_from: row.context_from.clone(),
        },
        state: if row.paused {
            JobState::Paused
        } else {
            JobState::Active
        },
        created_at: row
            .created_at
            .as_deref()
            .map(parse_ts)
            .unwrap_or_else(chrono::Utc::now),
    })
}

impl JobStore for FileJobStore {
    fn insert(&self, job: Job) -> primecortex_orchestrate::ScheduleResult<()> {
        let id = job.id.clone();
        write_schedule(&self.db, |tx| {
            if tx
                .get("jobs", id.as_bytes())
                .map_err(schedule_db_err)?
                .is_some()
            {
                return Err(primecortex_orchestrate::ScheduleError::Job(format!(
                    "job {id} already exists"
                )));
            }
            tx.put_json("jobs", id.as_bytes(), &PersistedJob::from_job(&job))
                .map_err(schedule_db_err)
        })
    }

    fn get(&self, id: &str) -> primecortex_orchestrate::ScheduleResult<Option<Job>> {
        match self
            .db
            .get("jobs", id.as_bytes())
            .map_err(schedule_db_err)?
        {
            Some(bytes) => {
                let row: PersistedJob = serde_json::from_slice(&bytes)
                    .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
                row_to_job(&row)
                    .map(Some)
                    .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))
            }
            None => Ok(None),
        }
    }

    fn replace(&self, job: Job) -> primecortex_orchestrate::ScheduleResult<()> {
        let id = job.id.clone();
        write_schedule(&self.db, |tx| {
            let Some(bytes) = tx.get("jobs", id.as_bytes()).map_err(schedule_db_err)? else {
                return Err(primecortex_orchestrate::ScheduleError::Job(format!(
                    "job {id} not found"
                )));
            };
            let existing: PersistedJob = serde_json::from_slice(&bytes)
                .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
            let runs = rotate_runs(
                existing.runs.clone(),
                primecortex_orchestrate::DEFAULT_MAX_RUNS_PER_JOB,
            );
            let row = PersistedJob::from_job(&job).with_runs(runs);
            tx.put_json("jobs", id.as_bytes(), &row)
                .map_err(schedule_db_err)
        })
    }

    fn remove(&self, id: &str) -> primecortex_orchestrate::ScheduleResult<bool> {
        write_schedule(&self.db, |tx| {
            tx.delete("jobs", id.as_bytes()).map_err(schedule_db_err)
        })
    }

    fn list(&self) -> primecortex_orchestrate::ScheduleResult<Vec<Job>> {
        let rows = self.db.scan_prefix("jobs", b"").map_err(schedule_db_err)?;
        let mut jobs = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            let row: PersistedJob = serde_json::from_slice(&bytes)
                .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
            jobs.push(
                row_to_job(&row)
                    .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?,
            );
        }
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(jobs)
    }

    fn record_run(
        &self,
        run: primecortex_orchestrate::RunRecord,
    ) -> primecortex_orchestrate::ScheduleResult<()> {
        let job_id = run.job_id.clone();
        write_schedule(&self.db, |tx| {
            let Some(bytes) = tx.get("jobs", job_id.as_bytes()).map_err(schedule_db_err)? else {
                // No such job row: nothing to append to (the registry
                // rejects runs for unknown jobs before calling here).
                return Ok(());
            };
            let mut existing: PersistedJob = serde_json::from_slice(&bytes)
                .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
            let mut runs = existing.runs.clone();
            runs.push(PersistedRun::from_record(&run));
            let runs = rotate_runs(runs, primecortex_orchestrate::DEFAULT_MAX_RUNS_PER_JOB);
            existing = existing.with_runs(runs);
            tx.put_json("jobs", job_id.as_bytes(), &existing)
                .map_err(schedule_db_err)
        })
    }

    fn runs_for(
        &self,
        id: &str,
    ) -> primecortex_orchestrate::ScheduleResult<Vec<primecortex_orchestrate::RunRecord>> {
        match self
            .db
            .get("jobs", id.as_bytes())
            .map_err(schedule_db_err)?
        {
            Some(bytes) => {
                let row: PersistedJob = serde_json::from_slice(&bytes)
                    .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
                Ok(row.runs.iter().map(|r| r.to_record(id)).collect())
            }
            None => Ok(Vec::new()),
        }
    }
}

/// Open the job registry backed by `<data_dir>/schedule.cdb`
/// (migrating a legacy `<data_dir>/schedule.json` on first use).
pub fn open_job_registry(data_dir: &Path) -> anyhow::Result<JobRegistry> {
    ensure_dir(data_dir)?;
    let store = FileJobStore::load(&data_dir.join(SCHEDULE_FILE_NAME))?;
    Ok(JobRegistry::with_store(store))
}

// ---------------------------------------------------------------------------
// Scheduler ticker: fire due jobs as agent turns, persist run history.
//
// `schedule run` (foreground) loops: every `interval` it asks the
// registry which jobs are due in the tick window ending now, runs
// each due job's prompt as one agent turn (deny-by-default approver:
// gated tools are refused unless the caller approves all), records
// the run in the registry — which persists `last_run`/`status`/history
// into schedule.json via FileJobStore — and sleeps until the next
// tick. Ctrl-C (tokio::signal) ends the loop cleanly; an in-flight
// turn is allowed to finish recording before exit because the signal
// is only observed between ticks.
// ---------------------------------------------------------------------------

use primecortex_orchestrate::{RunOutcomeKind, RunRecord};
use primecortex_provider::Provider;
use primecortex_tools::ToolRegistry;
use std::time::Duration;

/// Default ticker interval for `schedule run` when `--interval` is absent.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(30);

/// One fired job's outcome, returned by [`run_due_once`].
#[derive(Debug, Clone, PartialEq)]
pub struct FiredJob {
    /// Job that ran.
    pub job_id: String,
    /// Assistant text produced by the turn (empty on failure).
    pub text: String,
    /// `success` / `failed` / `cancelled` (mirrors the persisted status).
    pub status: String,
}

/// Bundled arguments for [`run_due_once`] / [`run_ticker`] (keeps the
/// public signatures under clippy's argument limit).
#[derive(Clone)]
pub struct TickerConfig {
    /// Provider the fired turns run against.
    pub provider: Arc<dyn Provider>,
    /// Tool registry for the fired turns (approval-gated tools still
    /// go through `approver`).
    pub tools: Arc<ToolRegistry>,
    /// Agent configuration (system prompt, reasoning effort, guardrails).
    pub cfg: primecortex_core::AgentConfig,
    /// Approver for gated tools (deny-by-default unless approving).
    pub approver: primecortex_core::agent::Approver,
    /// Working directory for jobs without their own `cwd` override.
    pub default_cwd: String,
    /// Tick interval: due window width and sleep between checks.
    pub interval: Duration,
    /// Maximum number of due jobs firing concurrently per tick
    /// (bounded parallelism: one hanging turn must not block the
    /// rest). `0` means unlimited. Default 4.
    pub max_concurrent: usize,
    /// Catch-up behaviour for slots missed while the ticker was
    /// down. Default [`primecortex_orchestrate::CatchUpPolicy::FireOnce`]
    /// (skip missed by default, fire once for the missed stretch).
    pub catch_up: primecortex_orchestrate::CatchUpPolicy,
    /// Previous tick instant (catch-up window lower bound). `None`
    /// behaves like "one tick ago". The ticker updates this every
    /// tick; tests set it explicitly.
    pub previous_tick: Option<chrono::DateTime<chrono::Utc>>,
    /// Optional durable store for the ticker cursor: when set, the
    /// ticker loads `previous_tick` from it at start (when the
    /// in-memory field is `None`) and persists every tick update,
    /// so missed slots catch up across restarts (F5).
    pub previous_tick_store: Option<Arc<FileJobStore>>,
    /// Optional heartbeat: when set, the ticker fires this heartbeat's
    /// prompt as an agent turn whenever it is due (see
    /// [`primecortex_orchestrate::Heartbeat::is_due`], first tick
    /// immediately, then every `heartbeat.interval`). `None` = no
    /// heartbeat (legacy behaviour). Wired by `schedule run
    /// --heartbeat SECONDS`.
    pub heartbeat: Option<primecortex_orchestrate::Heartbeat>,
    /// Last heartbeat wake (anchor for `is_due`); the ticker advances
    /// it after every fire. Tests set it explicitly (fake clock).
    pub heartbeat_last: Option<chrono::DateTime<chrono::Utc>>,
}

impl TickerConfig {
    /// Sensible defaults around provider/tools/cwd (sequential-safe
    /// concurrency is opted into by the caller via `max_concurrent`).
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: primecortex_core::AgentConfig,
        approver: primecortex_core::agent::Approver,
        default_cwd: impl Into<String>,
        interval: Duration,
    ) -> Self {
        Self {
            provider,
            tools,
            cfg,
            approver,
            default_cwd: default_cwd.into(),
            interval,
            max_concurrent: DEFAULT_MAX_CONCURRENT_JOBS,
            catch_up: primecortex_orchestrate::CatchUpPolicy::FireOnce,
            previous_tick: None,
            previous_tick_store: None,
            heartbeat: None,
            heartbeat_last: None,
        }
    }

    /// Effective concurrency limit (`0` = unlimited).
    fn concurrency(&self) -> usize {
        self.max_concurrent
    }

    /// Override the parallel firing bound (`None` keeps the default;
    /// `Some(0)` means unlimited).
    #[must_use]
    pub fn with_concurrency(mut self, value: Option<usize>) -> Self {
        if let Some(n) = value {
            self.max_concurrent = n;
        }
        self
    }

    /// Override the catch-up policy for missed slots.
    #[must_use]
    pub fn with_catch_up(mut self, policy: primecortex_orchestrate::CatchUpPolicy) -> Self {
        self.catch_up = policy;
        self
    }

    /// Attach a heartbeat (fires as an agent turn whenever due during
    /// the ticker loop; first tick immediately). `None` keeps the
    /// ticker heartbeat-free.
    #[must_use]
    pub fn with_heartbeat(mut self, heartbeat: Option<primecortex_orchestrate::Heartbeat>) -> Self {
        self.heartbeat = heartbeat;
        self
    }

    /// Attach the durable `previous_tick` store (see the field docs):
    /// the ticker loads the cursor at start and persists each tick.
    #[must_use]
    pub fn with_previous_tick_store(mut self, store: Arc<FileJobStore>) -> Self {
        self.previous_tick_store = Some(store);
        self
    }
}

/// Default bound on concurrently firing due jobs per tick.
pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 4;

/// Run every job due at `now` once, as an agent turn each, recording
/// history per job — in parallel, bounded by
/// [`TickerConfig::max_concurrent`] (0 = unlimited).
///
/// - Due set comes from the catch-up policy: with
///   [`CatchUpPolicy::FireOnce`](primecortex_orchestrate::CatchUpPolicy::FireOnce)
///   (default) slots missed while the ticker was down fire once for
///   the whole stretch; `SkipMissed` keeps the legacy
///   `(now - tick, now]` window; `CatchUp` replays up to `max_burst`
///   slots per job.
/// - Each job gets a fresh agent with the caller's approver (the CLI
///   passes deny-by-default for `schedule run` without `--approve-all`).
/// - `cwd` per job: the job's own `cwd` override, else `default_cwd`.
/// - The turn's history is not persisted as a chat session; only the
///   run record (start/finish/outcome/summary/duration) is, via the
///   registry's store (schedule.json for the CLI).
/// - A failing or hanging turn records `failed` (hanging only when
///   it eventually returns/errors) and never blocks the other due
///   jobs: they run concurrently under the semaphore bound, and a
///   record failure for one job does not stop the others from being
///   recorded/reported.
///
/// `now` is injected (fake-clock testable); production passes
/// `chrono::Utc::now()`.
pub async fn run_due_once(
    registry: &JobRegistry,
    cfg: &TickerConfig,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<FiredJob>> {
    let since = cfg
        .previous_tick
        .unwrap_or_else(|| now - chrono::Duration::from_std(cfg.interval).unwrap_or_default());
    let due = registry
        .due_jobs_since(since, now, cfg.interval, cfg.catch_up)
        .await
        .map_err(|e| anyhow::anyhow!("due_jobs: {e}"))?;
    // F5: claim each due (job, slot) transactionally before firing
    // so two tickers over one store fire a slot exactly once. No-op
    // without a lease store (legacy direct-call behaviour).
    let due = schedule_lease::claim_due_slots(cfg, due, now)?;
    fire_jobs(registry, cfg, due).await
}

/// Fire `due` jobs concurrently (bounded), recording each run.
/// Split out for tests that want direct control over the due set.
pub async fn fire_jobs(
    registry: &JobRegistry,
    cfg: &TickerConfig,
    due: Vec<primecortex_orchestrate::Job>,
) -> anyhow::Result<Vec<FiredJob>> {
    use futures::StreamExt as _;
    let limit = cfg.concurrency();
    let semaphore = if limit == 0 {
        None
    } else {
        Some(Arc::new(tokio::sync::Semaphore::new(limit)))
    };
    // Scoped concurrency (no spawn): each future borrows `registry`
    // and `cfg` from this scope; `buffer_unordered` bounds how many
    // are polled at once, the semaphore additionally caps the number
    // of turns actually in flight. A hanging turn occupies one slot
    // only — the remaining jobs still fire and record.
    let buffer = if limit == 0 { usize::MAX } else { limit.max(1) };
    let stream = futures::stream::iter(due)
        .map(|job| {
            let semaphore = semaphore.clone();
            async move {
                let _permit = match &semaphore {
                    Some(sem) => Some(
                        sem.acquire()
                            .await
                            .map_err(|e| anyhow::anyhow!("schedule semaphore closed: {e}"))?,
                    ),
                    None => None,
                };
                fire_one_turn(registry, cfg, &job).await
            }
        })
        .buffer_unordered(buffer);
    let results: Vec<anyhow::Result<FiredJob>> = stream.collect().await;
    let mut fired = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;
    for result in results {
        match result {
            Ok(fired_job) => fired.push(fired_job),
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    // A record failure for one job surfaces once, without losing the
    // other jobs' results.
    if let Some(err) = first_err {
        if fired.is_empty() {
            return Err(err);
        }
        eprintln!("schedule ticker: one due job failed to record: {err}");
    }
    // Stable order for logs/tests: by job id (parallel completion
    // order is nondeterministic).
    fired.sort_by(|a, b| a.job_id.cmp(&b.job_id));
    Ok(fired)
}

/// Fire one job's turn and record its run. A failing turn records
/// `failed`; a record failure propagates as `Err` (the caller keeps
/// the other jobs' results).
async fn fire_one_turn(
    registry: &JobRegistry,
    cfg: &TickerConfig,
    job: &primecortex_orchestrate::Job,
) -> anyhow::Result<FiredJob> {
    let started_at = chrono::Utc::now();
    let job_cwd = job
        .payload
        .cwd
        .clone()
        .unwrap_or_else(|| cfg.default_cwd.clone());
    let session = Session::new_draft(cfg.provider.slug(), cfg.provider.default_model(), &job_cwd);
    let agent = primecortex_core::Agent::new(
        Arc::clone(&cfg.provider),
        Arc::clone(&cfg.tools),
        cfg.cfg.clone(),
    )
    .with_approver(Arc::clone(&cfg.approver))
    // Code Mode gate (A3): inner codemode.execute calls run through
    // the ticker approver instead of being refused outright.
    .with_codemode_gate(session.id.to_string());
    let ctx = primecortex_tools::ToolContext {
        cwd: job_cwd.clone(),
        session_id: session.id.to_string(),
    };
    let mut history: Vec<Message> = Vec::new();
    let (outcome_kind, summary) = match agent
        .run_turn(&mut history, job.payload.prompt.clone(), &ctx)
        .await
    {
        Ok(out) => {
            let status = if out.cancelled {
                RunOutcomeKind::Cancelled
            } else {
                RunOutcomeKind::Success
            };
            let mut text = out.text.clone();
            if text.is_empty() {
                text = format!("(no text; tools: {})", out.tools_run.join(", "));
            }
            (status, text)
        }
        Err(e) => (RunOutcomeKind::Failed, e.to_string()),
    };
    let finished_at = chrono::Utc::now();
    let duration_ms = u64::try_from(
        finished_at
            .signed_duration_since(started_at)
            .num_milliseconds()
            .max(0),
    )
    .unwrap_or(0);
    let status = outcome_label(outcome_kind).to_owned();
    registry
        .record_run(RunRecord {
            job_id: job.id.clone(),
            started_at,
            finished_at: Some(finished_at),
            outcome: outcome_kind,
            summary: summary.clone(),
            duration_ms: Some(duration_ms),
        })
        .await
        .map_err(|e| anyhow::anyhow!("record run for {}: {e}", job.id))?;
    Ok(FiredJob {
        job_id: job.id.clone(),
        text: summary,
        status,
    })
}

/// One fired heartbeat outcome (mirrors [`FiredJob`] for the ticker log).
#[derive(Debug, Clone, PartialEq)]
pub struct FiredHeartbeat {
    /// Heartbeat id.
    pub heartbeat_id: String,
    /// Assistant text produced by the wake turn (empty on failure).
    pub text: String,
    /// `success` / `failed` / `cancelled`.
    pub status: String,
}

/// Fire the configured heartbeat once when due at `now` (fake-clock
/// testable). Returns `Ok(None)` when no heartbeat is configured or
/// none is due; advances `cfg.heartbeat_last` on a fire. The wake
/// turn runs like a due job's turn (deny-by-default approver from
/// `cfg`) but is **not** recorded in the job registry — heartbeats
/// are wake-ups, not cron jobs (no `schedule.json` history).
pub async fn fire_heartbeat_if_due(
    cfg: &TickerConfig,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Option<FiredHeartbeat>> {
    let Some(heartbeat) = &cfg.heartbeat else {
        return Ok(None);
    };
    if !heartbeat.is_due(cfg.heartbeat_last, now) {
        return Ok(None);
    }
    let session = Session::new_draft(
        cfg.provider.slug(),
        cfg.provider.default_model(),
        &cfg.default_cwd,
    );
    let agent = primecortex_core::Agent::new(
        Arc::clone(&cfg.provider),
        Arc::clone(&cfg.tools),
        cfg.cfg.clone(),
    )
    .with_approver(Arc::clone(&cfg.approver))
    // Code Mode gate (A3): inner codemode.execute calls run through
    // the ticker approver instead of being refused outright.
    .with_codemode_gate(session.id.to_string());
    let ctx = primecortex_tools::ToolContext {
        cwd: cfg.default_cwd.clone(),
        session_id: session.id.to_string(),
    };
    let mut history: Vec<Message> = Vec::new();
    let (status, text) = match agent
        .run_turn(&mut history, heartbeat.prompt.clone(), &ctx)
        .await
    {
        Ok(out) => {
            let mut t = out.text.clone();
            if t.is_empty() {
                t = format!("(no text; tools: {})", out.tools_run.join(", "));
            }
            (
                if out.cancelled {
                    "cancelled"
                } else {
                    "success"
                }
                .to_owned(),
                t,
            )
        }
        Err(e) => ("failed".to_owned(), e.to_string()),
    };
    Ok(Some(FiredHeartbeat {
        heartbeat_id: heartbeat.id.clone(),
        text,
        status,
    }))
}

/// Foreground ticker: check for due jobs every `interval`, fire them
/// via [`run_due_once`], print one line per fired job to stdout, and
/// stop cleanly on Ctrl-C / SIGTERM (observed between ticks, so a
/// turn in flight always finishes and records its run first).
///
/// Resolves when the stop signal fires. `now_fn` is injected for
/// tests (fake clock); production passes `Utc::now`.
pub async fn run_ticker<F>(
    registry: JobRegistry,
    mut cfg: TickerConfig,
    mut now_fn: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> chrono::DateTime<chrono::Utc>,
{
    println!(
        "schedule ticker: checking every {}s (Ctrl-C to stop)",
        cfg.interval.as_secs()
    );
    if cfg.interval.is_zero() {
        cfg.interval = Duration::from_secs(1);
    }
    // Durable cursor: resume the catch-up window where the last
    // ticker process left it (F5), unless the caller set it.
    if cfg.previous_tick.is_none()
        && let Some(store) = &cfg.previous_tick_store
    {
        match store.previous_tick() {
            Ok(Some(t)) => cfg.previous_tick = Some(t),
            Ok(None) => {}
            Err(e) => eprintln!("schedule ticker: previous_tick load failed: {e}"),
        }
    }
    // F5: resume the heartbeat wake interval from the persisted
    // anchor so a restart does not fire an immediate extra wake.
    if cfg.heartbeat_last.is_none()
        && let Some(store) = &cfg.previous_tick_store
        && let Ok(Some(t)) = store.heartbeat_last()
    {
        cfg.heartbeat_last = Some(t);
    }
    let interval = cfg.interval;
    let mut ticker = tokio::time::interval(interval);
    // Fire immediately on start (first tick), then every interval.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                println!("schedule ticker: stopping (signal received)");
                return Ok(());
            }
            _ = ticker.tick() => {
                let now = now_fn();
                // Heartbeat first (wake-up semantics): fire when due,
                // then advance the anchor so the next wake is one
                // interval later — never burst-fire missed wakes.
                match schedule_lease::fire_heartbeat_claimed(&cfg, now).await {
                    Ok((Some(fired_hb), _)) => {
                        println!(
                            "heartbeat {} [{}]: {}",
                            fired_hb.heartbeat_id,
                            fired_hb.status,
                            fired_hb.text.replace('\n', " ")
                        );
                        cfg.heartbeat_last = Some(now);
                    }
                    // Lost the wake-slot claim: adopt the persisted
                    // anchor the winning ticker wrote (F5).
                    Ok((None, Some(adopted))) => {
                        cfg.heartbeat_last = Some(adopted);
                    }
                    Ok((None, None)) => {}
                    Err(e) => eprintln!("schedule ticker: heartbeat failed: {e}"),
                }
                match run_due_once(&registry, &cfg, now).await {
                    Ok(fired) => {
                        for f in &fired {
                            println!(
                                "fired {} [{}]: {}",
                                f.job_id,
                                f.status,
                                f.text.replace('\n', " ")
                            );
                        }
                    }
                    Err(e) => eprintln!("schedule ticker: tick failed: {e}"),
                }
                // Advance the catch-up cursor only *after* firing:
                // slots missed during this tick's work are handled by
                // the configured policy on the next tick, but this
                // tick's own window must not collapse to empty.
                cfg.previous_tick = Some(now);
                if let Some(store) = &cfg.previous_tick_store
                    && let Err(e) = store.set_previous_tick(now)
                {
                    eprintln!("schedule ticker: previous_tick persist failed: {e}");
                }
            }
        }
    }
}

/// Convenience ticker over the builtin tool registry and real clock.
pub async fn run_schedule_ticker(registry: JobRegistry, cfg: TickerConfig) -> anyhow::Result<()> {
    run_ticker(registry, cfg, chrono::Utc::now).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_media_env_defaults_to_strip_and_fails_closed() {
        assert_eq!(
            media_policy_from_value(None),
            (MediaPolicy::Strip, None),
            "unset means strip for file-backed stores"
        );
        assert_eq!(
            media_policy_from_value(Some("strip")),
            (MediaPolicy::Strip, None)
        );
        assert_eq!(
            media_policy_from_value(Some("keep")),
            (MediaPolicy::Keep, None)
        );
        assert_eq!(
            media_policy_from_value(Some(" Keep ")),
            (MediaPolicy::Keep, None)
        );
        let (policy, warning) = media_policy_from_value(Some("bogus"));
        assert_eq!(policy, MediaPolicy::Strip, "invalid values fail closed");
        let warning = warning.expect("invalid value must warn");
        assert!(
            warning.contains("bogus"),
            "warning names the offending value: {warning}"
        );
    }

    #[test]
    fn data_dir_precedence() {
        let explicit = Path::new("/tmp/explicit");
        let env = Path::new("/tmp/envdir");
        assert_eq!(
            resolve_data_dir(Some(explicit), Some(env)),
            explicit.to_path_buf()
        );
        assert_eq!(resolve_data_dir(None, Some(env)), env.to_path_buf());
        let fallback = resolve_data_dir(None, None);
        assert!(
            fallback.ends_with("primecortex") || fallback.ends_with("primecortex-data"),
            "fallback {fallback:?}"
        );
    }

    #[test]
    fn data_dir_windows_fallback_and_empty_explicit() {
        // CLI-29: with no XDG, Windows per-user app data wins over the
        // cwd-relative fallback; LOCALAPPDATA beats APPDATA.
        let local = PathBuf::from("C:\\Users\\u\\AppData\\Local");
        let roaming = PathBuf::from("C:\\Users\\u\\AppData\\Roaming");
        assert_eq!(
            resolve_data_dir_with(None, None, None, Some(local.clone()), Some(roaming.clone())),
            local.join("primecortex")
        );
        assert_eq!(
            resolve_data_dir_with(None, None, None, None, Some(roaming.clone())),
            roaming.join("primecortex")
        );
        // XDG still beats the Windows fallbacks.
        let xdg = PathBuf::from("/xdg");
        assert_eq!(
            resolve_data_dir_with(None, None, Some(xdg.clone()), Some(local), None),
            xdg.join("primecortex")
        );
        // Empty explicit/env paths are absent, never the cwd.
        assert_eq!(
            resolve_data_dir_with(Some(Path::new("")), Some(Path::new("")), None, None, None),
            PathBuf::from("./primecortex-data")
        );
    }

    #[test]
    fn secret_line_reads_stripped_line_from_pipe() {
        // CLI-19 non-TTY path: one stripped line (tests/pipes have
        // no terminal to suppress echo on).
        let mut cursor = std::io::Cursor::new(b"hunter2\nrest".to_vec());
        let line = read_secret_line_from(&mut cursor).expect("pipe secret line");
        assert_eq!(line, "hunter2");
    }

    #[test]
    fn approval_answer_parsing() {
        assert!(parse_approval_answer(Some("y")));
        assert!(parse_approval_answer(Some(" Y ")));
        assert!(parse_approval_answer(Some("yes")));
        assert!(!parse_approval_answer(Some("")));
        assert!(!parse_approval_answer(Some("n")));
        assert!(!parse_approval_answer(None));
    }

    #[test]
    fn approval_answer_ext_parsing_and_prompt() {
        assert_eq!(parse_approval_answer_ext(Some("y")), ApprovalAnswer::Yes);
        assert_eq!(parse_approval_answer_ext(Some("YES")), ApprovalAnswer::Yes);
        assert_eq!(
            parse_approval_answer_ext(Some(" always ")),
            ApprovalAnswer::Always
        );
        assert_eq!(parse_approval_answer_ext(Some("a")), ApprovalAnswer::Always);
        assert_eq!(parse_approval_answer_ext(Some("n")), ApprovalAnswer::No);
        assert_eq!(parse_approval_answer_ext(Some("")), ApprovalAnswer::No);
        assert_eq!(parse_approval_answer_ext(None), ApprovalAnswer::No);
        let prompt = approval_prompt_with_always(
            "shell.run",
            &serde_json::json!({"command": "cargo test *"}),
        );
        assert!(prompt.contains("[y/N/always]"), "{prompt}");
    }

    #[test]
    fn remember_exact_approval_writes_only_data_dir_rules() {
        use primecortex_core::rules::PolicyRuleSet;
        let base = std::env::temp_dir().join(format!(
            "pcx4-remember-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let data = base.join("data");
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).expect("ws dir");
        let args = serde_json::json!({"command": "echo *"});
        remember_exact_approval(&data, "shell.run", &args).expect("remember");
        // Idempotent: a second identical remember keeps one rule.
        remember_exact_approval(&data, "shell.run", &args).expect("remember again");
        let set = PolicyRuleSet::load_default(Some(&data), Some(&ws)).expect("load");
        assert_eq!(
            set.rules.len(),
            1,
            "exactly one saved rule: {:?}",
            set.rules
        );
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(primecortex_core::GuardrailDecision::Allow)
        );
        assert!(
            !ws.join(".primecortex").join("rules.toml").exists(),
            "workspace rules file must never be written by this path"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn markdown_jsonl_json_rendering() {
        let session = Session::new_draft("fake", "fake-model", "/tmp");
        let messages = vec![
            Message::user("frage eins"),
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text {
                    text: "antwort".into(),
                }],
            },
        ];
        let md = render_markdown(&session, &messages);
        assert!(md.contains("### user"));
        assert!(md.contains("frage eins"));
        let jsonl = render_jsonl(&session, &messages);
        let lines: Vec<&str> = jsonl.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 3);
        let doc: serde_json::Value =
            serde_json::from_str(&render_transcript_json(&session, &messages)).expect("json");
        assert_eq!(doc["messages"].as_array().expect("arr").len(), 2);
    }

    #[test]
    fn grep_finds_transcript_text() {
        let store = SessionStore::in_memory().expect("store");
        let session = Session::new_draft("fake", "fake-model", "/tmp");
        store
            .save(
                &session,
                &[
                    Message::user("suche nach zenith"),
                    Message {
                        role: Role::Assistant,
                        content: vec![ContentPart::Text {
                            text: "nichts".into(),
                        }],
                    },
                ],
            )
            .expect("save");
        let hits = grep_sessions(&store, "ZENITH").expect("grep");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].index, 0);
        assert!(hits[0].snippet.contains("suche nach zenith"));
    }

    #[test]
    fn schedule_file_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "pc-cli-schedule-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = FileJobStore::load(&dir.join(SCHEDULE_FILE_NAME)).expect("load empty");
        let schedule = primecortex_orchestrate::CronSchedule::parse("0 9 * * *").expect("cron");
        let tz =
            primecortex_orchestrate::schedule::cron::parse_zone("Europe/Berlin").expect("zone");
        store
            .insert(Job {
                id: "morning-1".into(),
                label: "morning".into(),
                expression: "0 9 * * *".into(),
                zone: "Europe/Berlin".into(),
                schedule,
                tz,
                payload: JobPayload {
                    prompt: "say hi".into(),
                    cwd: None,
                    context_from: None,
                },
                state: JobState::Active,
                created_at: chrono::Utc::now(),
            })
            .expect("insert");
        let reloaded = FileJobStore::load(&dir.join(SCHEDULE_FILE_NAME)).expect("reload");
        let jobs = reloaded.list().expect("list");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "morning-1");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn run_history_persists_last_run_and_status() {
        let dir = std::env::temp_dir().join(format!(
            "pc-cli-schedule-runs-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let reg = open_job_registry(&dir).expect("registry");
        let job = reg
            .create(NewJob::new("ticker", "* * * * * *", "UTC", "say hi"))
            .await
            .expect("create");
        reg.record_run(RunRecord {
            job_id: job.id.clone(),
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
            outcome: RunOutcomeKind::Success,
            summary: "ready".to_owned(),
            duration_ms: Some(3),
        })
        .await
        .expect("record");
        // The schedule.cdb jobs row carries last_run/status/runs.
        {
            let db =
                Db::open(dir.join(SCHEDULE_DB_NAME), Options::default()).expect("open schedule db");
            let bytes = db
                .get("jobs", job.id.as_bytes())
                .expect("get")
                .expect("row");
            let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            assert!(!doc["last_run"].is_null(), "last_run persisted: {doc}");
            assert_eq!(doc["status"], serde_json::json!("success"));
            assert_eq!(doc["runs"].as_array().expect("runs").len(), 1);
        }
        // Fresh registry over the same dir sees the history.
        let reg2 = open_job_registry(&dir).expect("reopen");
        let runs = reg2.runs_for(&job.id).await.expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].summary, "ready");
        assert_eq!(runs[0].outcome, RunOutcomeKind::Success);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_due_once_fires_due_job_with_fake_provider() {
        use primecortex_provider::fake::FakeProvider;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "pc-cli-ticker-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let reg = open_job_registry(&dir).expect("registry");
        // Seconds-field cron: due every second.
        let job = reg
            .create(NewJob::new(
                "every-sec",
                "* * * * * *",
                "UTC",
                "tick prompt",
            ))
            .await
            .expect("create");
        let now = chrono::Utc::now();
        let fired = run_due_once(
            &reg,
            &TickerConfig::new(
                Arc::new(FakeProvider::text_only("ready")),
                Arc::new(primecortex_tools::builtin_registry()),
                primecortex_core::AgentConfig::default(),
                deny_all_approver(),
                "/tmp",
                Duration::from_secs(30),
            ),
            now,
        )
        .await
        .expect("run due once");
        assert_eq!(fired.len(), 1, "expected one fired job: {fired:?}");
        assert_eq!(fired[0].job_id, job.id);
        assert_eq!(fired[0].status, "success");
        assert_eq!(fired[0].text, "ready");
        // History persisted to schedule.cdb and visible after reopen.
        let reg2 = open_job_registry(&dir).expect("reopen");
        let runs = reg2.runs_for(&job.id).await.expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].outcome, RunOutcomeKind::Success);
        {
            let db =
                Db::open(dir.join(SCHEDULE_DB_NAME), Options::default()).expect("open schedule db");
            let bytes = db
                .get("jobs", job.id.as_bytes())
                .expect("get")
                .expect("row");
            let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            assert_eq!(doc["status"], serde_json::json!("success"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Code Mode gate on the schedule ticker surface (W2 item 2):
    /// `fire_one_turn` attaches the gate after the ticker approver,
    /// so an inner mutating `fs.write` runs when the ticker
    /// approver approves (without the gate the tools crate would
    /// refuse it outright and no file would appear).
    #[tokio::test]
    async fn ticker_inner_write_runs_through_the_gate() {
        use primecortex_provider::fake::ScriptedToolProvider;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "pc-cli-ticker-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.canonicalize().expect("canonical");
        let reg = open_job_registry(&dir).expect("registry");
        let job = reg
            .create(NewJob::new(
                "gate",
                "* * * * * *",
                "UTC",
                "write via codemode",
            ))
            .await
            .expect("create");
        let provider: Arc<dyn primecortex_provider::Provider> =
            Arc::new(ScriptedToolProvider::one_call(
                "codemode.execute",
                serde_json::json!({
                    "code": r#"invoke("fs.write", #{ path: "inner.txt", content: "via-gate" })"#
                }),
            ));
        let cfg = TickerConfig::new(
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            approve_all_approver(),
            cwd.to_string_lossy().into_owned(),
            Duration::from_secs(30),
        );
        let fired = fire_one_turn(&reg, &cfg, &job).await.expect("fire");
        assert_eq!(fired.status, "success", "{fired:?}");
        assert_eq!(
            std::fs::read_to_string(cwd.join("inner.txt")).expect("inner write ran via gate"),
            "via-gate"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Provider whose stream hangs until released (per-prompt gate):
    /// proves a hanging turn holds only its own slot.
    struct GatedProvider {
        hang_gate: std::sync::Arc<tokio::sync::Notify>,
        entered: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for GatedProvider {
        fn slug(&self) -> &str {
            "gated"
        }
        fn default_model(&self) -> &str {
            "gated-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            let prompt = req
                .messages
                .last()
                .and_then(|m| m.content.first())
                .map(|p| match p {
                    primecortex_types::ContentPart::Text { text } => text.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            self.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if prompt.contains("hang") {
                self.hang_gate.notified().await;
            }
            use primecortex_provider::ProviderEvent;
            let events = vec![
                Ok(ProviderEvent::TextDelta(format!("echo:{prompt}"))),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hanging_turn_does_not_block_other_due_jobs() {
        use primecortex_provider::fake::FakeProvider;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "pc-cli-parallel-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let reg = Arc::new(open_job_registry(&dir).expect("registry"));
        let hang_job = reg
            .create(NewJob::new("hang", "* * * * * *", "UTC", "hang please"))
            .await
            .expect("create hang");
        let fast_job = reg
            .create(NewJob::new("fast", "* * * * * *", "UTC", "fast please"))
            .await
            .expect("create fast");
        let _ = FakeProvider::text_only("unused");

        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(GatedProvider {
            hang_gate: Arc::clone(&gate),
            entered: Arc::clone(&entered),
        });
        let cfg = TickerConfig::new(
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            deny_all_approver(),
            "/tmp",
            Duration::from_secs(30),
        )
        .with_concurrency(Some(4));

        // Fire both due jobs; the hanging one must not stop the fast
        // one from completing + recording while it is still gated.
        let hang_id = hang_job.id.clone();
        let fast_id = fast_job.id.clone();
        let reg2 = Arc::clone(&reg);
        let cfg2 = cfg.clone();
        let fire = tokio::spawn(async move {
            let due = vec![
                reg2.get(&hang_id).await.expect("hang job"),
                reg2.get(&fast_id).await.expect("fast job"),
            ];
            fire_jobs(&reg2, &cfg2, due).await
        });

        // Wait until both streams were entered (or fail loudly).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while entered.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "both turns must start concurrently (entered={})",
                entered.load(std::sync::atomic::Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The fast job's run is recorded even though the hang job's
        // turn is still blocked on the gate.
        let poll_deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let runs = reg.runs_for(&fast_job.id).await.expect("fast runs");
            if !runs.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < poll_deadline,
                "fast job must complete while hang job is gated"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            reg.runs_for(&hang_job.id)
                .await
                .expect("hang runs")
                .is_empty(),
            "hanging turn must not have recorded yet"
        );

        // Release the gate: the tick then completes with both results.
        gate.notify_waiters();
        let fired = tokio::time::timeout(Duration::from_secs(10), fire)
            .await
            .expect("fire must finish after release")
            .expect("join")
            .expect("fire jobs");
        assert_eq!(fired.len(), 2, "both jobs fired: {fired:?}");
        assert_eq!(
            reg.runs_for(&hang_job.id).await.expect("hang runs").len(),
            1
        );
        assert_eq!(
            reg.runs_for(&fast_job.id).await.expect("fast runs").len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn schedule_db_rotates_run_history() {
        use primecortex_orchestrate::DEFAULT_MAX_RUNS_PER_JOB;

        let dir = std::env::temp_dir().join(format!(
            "pc-cli-rotate-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let reg = open_job_registry(&dir).expect("registry");
        let job = reg
            .create(NewJob::new("rot", "* * * * * *", "UTC", "p"))
            .await
            .expect("create");
        let total = DEFAULT_MAX_RUNS_PER_JOB + 7;
        for i in 0..total {
            reg.record_run(RunRecord {
                job_id: job.id.clone(),
                started_at: chrono::Utc::now(),
                finished_at: Some(chrono::Utc::now()),
                outcome: RunOutcomeKind::Success,
                summary: format!("run-{i}"),
                duration_ms: Some(1),
            })
            .await
            .expect("record");
        }
        // In-memory view rotated...
        let runs = reg.runs_for(&job.id).await.expect("runs");
        assert_eq!(runs.len(), DEFAULT_MAX_RUNS_PER_JOB);
        assert_eq!(
            runs[0].summary,
            format!("run-{}", total - DEFAULT_MAX_RUNS_PER_JOB)
        );
        // ... and the schedule.cdb row carries at most N entries.
        let persisted_runs = {
            let db =
                Db::open(dir.join(SCHEDULE_DB_NAME), Options::default()).expect("open schedule db");
            let bytes = db
                .get("jobs", job.id.as_bytes())
                .expect("get")
                .expect("row");
            let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            doc["runs"].as_array().expect("runs array").len()
        };
        assert_eq!(persisted_runs, DEFAULT_MAX_RUNS_PER_JOB);
        // Reopen: still bounded.
        let reg2 = open_job_registry(&dir).expect("reopen");
        assert_eq!(
            reg2.runs_for(&job.id).await.expect("runs").len(),
            DEFAULT_MAX_RUNS_PER_JOB
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;
    use primecortex_orchestrate::Heartbeat;
    use primecortex_provider::fake::FakeProvider;
    use std::time::Duration;

    fn heartbeat_cfg(last: Option<chrono::DateTime<chrono::Utc>>) -> TickerConfig {
        let mut cfg = TickerConfig::new(
            Arc::new(FakeProvider::text_only("ready")),
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            deny_all_approver(),
            "/tmp",
            Duration::from_secs(30),
        )
        .with_heartbeat(Some(Heartbeat::new(
            "hb1",
            "check goals",
            Duration::from_secs(60),
        )));
        cfg.heartbeat_last = last;
        cfg
    }

    #[tokio::test]
    async fn heartbeat_fires_immediately_then_waits_for_interval() {
        let t0 = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).expect("t0");
        let mut cfg = heartbeat_cfg(None);
        // First wake: never woken => due now.
        let fired = fire_heartbeat_if_due(&cfg, t0).await.expect("fire 1");
        let fired = fired.expect("must fire on first tick");
        assert_eq!(fired.heartbeat_id, "hb1");
        assert_eq!(fired.status, "success");
        assert_eq!(fired.text, "ready");
        cfg.heartbeat_last = Some(t0);
        // +30s: interval (60s) not elapsed => no fire.
        let early = fire_heartbeat_if_due(&cfg, t0 + chrono::Duration::seconds(30))
            .await
            .expect("fire early");
        assert!(early.is_none(), "must not fire before interval: {early:?}");
        // +60s: due again.
        let due = fire_heartbeat_if_due(&cfg, t0 + chrono::Duration::seconds(60))
            .await
            .expect("fire due");
        assert!(due.is_some(), "must fire at interval boundary");
    }

    #[tokio::test]
    async fn heartbeat_disabled_and_absent_never_fire() {
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).expect("now");
        let mut cfg = heartbeat_cfg(None);
        if let Some(hb) = &mut cfg.heartbeat {
            hb.enabled = false;
        }
        assert!(
            fire_heartbeat_if_due(&cfg, now)
                .await
                .expect("call")
                .is_none()
        );
        let bare = TickerConfig::new(
            Arc::new(FakeProvider::text_only("ready")),
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            deny_all_approver(),
            "/tmp",
            Duration::from_secs(30),
        );
        assert!(
            fire_heartbeat_if_due(&bare, now)
                .await
                .expect("call")
                .is_none()
        );
    }
}

#[cfg(test)]
mod schedule_store_tests {
    use super::*;
    use primecortex_orchestrate::schedule::registry::{JobPayload, JobState};
    fn test_job(id: &str) -> Job {
        let schedule = primecortex_orchestrate::CronSchedule::parse("0 9 * * *").expect("cron");
        let tz = primecortex_orchestrate::schedule::cron::parse_zone("UTC").expect("zone");
        Job {
            id: id.to_owned(),
            label: format!("label-{id}"),
            expression: "0 9 * * *".into(),
            zone: "UTC".into(),
            schedule,
            tz,
            payload: JobPayload {
                prompt: "say hi".into(),
                cwd: None,
                context_from: None,
            },
            state: JobState::Active,
            created_at: chrono::Utc::now(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pc-sched-{tag}-{}-{n}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn schedule_json_fixture_migrates() {
        let dir = temp_dir("migrate");
        let path = dir.join(SCHEDULE_FILE_NAME);
        let fixture = serde_json::json!([{
            "id": "job-1",
            "label": "morning",
            "expression": "0 9 * * *",
            "zone": "Europe/Berlin",
            "prompt": "say hi",
            "cwd": null,
            "context_from": null,
            "paused": false,
            "last_run": "2026-01-01T09:00:00+00:00",
            "status": "success",
            "runs": [{
                "started_at": "2026-01-01T09:00:00+00:00",
                "finished_at": "2026-01-01T09:00:05+00:00",
                "outcome": "success",
                "summary": "ready",
                "duration_ms": 5000
            }]
        }])
        .to_string();
        std::fs::write(&path, &fixture).expect("write fixture");
        let store = FileJobStore::load(&path).expect("migrating load");
        let jobs = store.list().expect("list");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "job-1");
        assert_eq!(jobs[0].label, "morning");
        let runs = store.runs_for("job-1").expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].summary, "ready");
        assert!(!path.exists(), "legacy schedule.json renamed onto backup");
        let bak = PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read_to_string(&bak).expect("bak"), fixture);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&bak)
                .expect("bak meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "backup must be created 0600");
        }
        assert!(dir.join(SCHEDULE_DB_NAME).is_dir());
        // Idempotent second load.
        let store2 = FileJobStore::load(&path).expect("second load");
        assert_eq!(store2.list().expect("list").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedule_sqlite_legacy_fails_closed_with_backup() {
        // E4: a legacy SQLite schedule file fails closed naming
        // the backup; original byte-identical in place.
        let dir = temp_dir("sqlite-legacy");
        let path = dir.join(SCHEDULE_FILE_NAME);
        let legacy = b"SQLite format 3\0legacy-schedule";
        std::fs::write(&path, legacy).expect("write legacy");
        let err = open_schedule_db(&path).expect_err("sqlite legacy must fail closed");
        assert!(err.to_string().contains("not imported"), "{err}");
        let bak = PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("bak"), legacy.to_vec());
        assert_eq!(std::fs::read(&path).expect("legacy"), legacy.to_vec());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn previous_tick_survives_reopen() {
        let dir = temp_dir("tick");
        let path = dir.join(SCHEDULE_FILE_NAME);
        let tick = chrono::DateTime::parse_from_rfc3339("2026-12-15T10:30:00+00:00")
            .expect("ts")
            .with_timezone(&chrono::Utc);
        {
            let store = FileJobStore::load(&path).expect("load");
            assert!(store.previous_tick().expect("tick").is_none());
            store.set_previous_tick(tick).expect("set tick");
        }
        let store = FileJobStore::load(&path).expect("reload");
        assert_eq!(store.previous_tick().expect("tick"), Some(tick));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_schedule_json_starts_fresh_with_backup() {
        for bytes in [&b""[..], &b"  \n\t"[..]] {
            let dir = temp_dir("empty");
            let path = dir.join(SCHEDULE_FILE_NAME);
            std::fs::write(&path, bytes).expect("write empty legacy");
            let store = FileJobStore::load(&path).expect("empty legacy opens fresh");
            assert!(store.list().expect("list").is_empty());
            store.insert(test_job("after-empty")).expect("insert");
            drop(store);
            let bak = PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
            assert_eq!(
                std::fs::read(&bak).expect("backup exists"),
                bytes.to_vec(),
                "original bytes preserved in backup"
            );
            assert!(!path.exists(), "empty legacy renamed onto backup");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn created_at_survives_restart_and_migration() {
        let fixed = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00")
            .expect("ts")
            .with_timezone(&chrono::Utc);
        // Insert path: created_at persists across reopen.
        let dir = temp_dir("created-at");
        let path = dir.join(SCHEDULE_FILE_NAME);
        {
            let store = FileJobStore::load(&path).expect("load");
            let mut job = test_job("dated");
            job.created_at = fixed;
            store.insert(job).expect("insert");
        }
        let store = FileJobStore::load(&path).expect("reopen");
        assert_eq!(
            store.get("dated").expect("get").expect("job").created_at,
            fixed
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);

        // Migration path: fixture value migrates; a job without the
        // field gets load time once, stored identically thereafter.
        let dir = temp_dir("created-at-migrate");
        let path = dir.join(SCHEDULE_FILE_NAME);
        let fixture = serde_json::json!([
            {
                "id": "dated", "label": "dated", "expression": "0 9 * * *",
                "zone": "UTC", "prompt": "hi", "cwd": null, "context_from": null,
                "paused": false, "created_at": "2026-01-02T03:04:05+00:00"
            },
            {
                "id": "undated", "label": "undated", "expression": "0 9 * * *",
                "zone": "UTC", "prompt": "hi", "cwd": null, "context_from": null,
                "paused": false
            }
        ])
        .to_string();
        std::fs::write(&path, &fixture).expect("write fixture");
        let before = chrono::Utc::now();
        let first_stamp;
        {
            let store = FileJobStore::load(&path).expect("migrating load");
            assert_eq!(
                store.get("dated").expect("get").expect("job").created_at,
                fixed,
                "fixture created_at migrates verbatim"
            );
            let undated = store.get("undated").expect("get").expect("job");
            assert!(
                undated.created_at >= before && undated.created_at <= chrono::Utc::now(),
                "undated job stamped at load time: {}",
                undated.created_at
            );
            first_stamp = undated.created_at;
        }
        let store = FileJobStore::load(&path).expect("second load");
        assert_eq!(
            store.get("undated").expect("get").expect("job").created_at,
            first_stamp,
            "load-time stamp was stored, not re-stamped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_handles_concurrent_add_update_lose_nothing() {
        let dir = temp_dir("concurrent");
        let path = dir.join(SCHEDULE_FILE_NAME);
        let h1 = FileJobStore::load(&path).expect("h1");
        let h2 = FileJobStore::load(&path).expect("h2");
        let (s1, s2) = (h1.clone(), h2.clone());
        std::thread::scope(|scope| {
            let t1 = scope.spawn(move || {
                for i in 0..15 {
                    s1.insert(test_job(&format!("one-{i}"))).expect("insert1");
                }
            });
            let t2 = scope.spawn(move || {
                for i in 0..15 {
                    s2.insert(test_job(&format!("two-{i}"))).expect("insert2");
                }
            });
            t1.join().expect("t1");
            t2.join().expect("t2");
        });
        // Cross-handle updates: h1 replaces a job h2 inserted.
        let mut job = h2.get("two-3").expect("get").expect("job");
        job.label = "renamed".to_owned();
        h1.replace(job).expect("cross-handle replace");
        let fresh = FileJobStore::load(&path).expect("reopen");
        let listed = fresh.list().expect("list");
        assert_eq!(listed.len(), 30);
        assert_eq!(
            fresh.get("two-3").expect("get").expect("job").label,
            "renamed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Panic-proof cover for audited CLI chunkers/titles:
/// multi-byte input at every limit (0..=40) must never split a char.
#[cfg(test)]
mod utf8_smoke_tests {
    use crate::telegram::types::{chunk_text as telegram_chunk, strip_bot_mention};
    use crate::web::titles::derive_smart_title;

    #[test]
    fn audited_chunkers_survive_multibyte_text() {
        let text = "ä♣😀中 word, e\u{301}clair … more→text here ".repeat(30);
        for limit in 1..=40 {
            for chunk in telegram_chunk(&text, limit) {
                assert!(chunk.chars().count() <= limit.max(1), "limit {limit}");
            }
            for chunk in crate::gateways::chunk_text(&text, limit) {
                // The gateway chunker prefers newline splits and may
                // overshoot a tiny limit on a single long line; the
                // invariant under test is "no panic + valid UTF-8".
                assert!(!chunk.is_empty(), "limit {limit}");
            }
        }
        let _ = strip_bot_mention("@bot ä♣😀 hallo");
        let _ = derive_smart_title("öffne mal ä♣😀 einen Bericht");
        let _ = derive_smart_title("please ä♣😀中 write a plan");
    }
}
