//! Shared plumbing for the `primecortex` binary: data-dir resolution,
//! terminal approval prompts, session export/grep rendering and the
//! durable schedule file behind the orchestrate [`JobRegistry`].
//!
//! Everything here is deterministic and network-free so the CLI
//! integration tests can drive it against temp dirs with a fake
//! provider only.

use primecortex_core::SessionStore;
use primecortex_orchestrate::schedule::registry::{Job, JobPayload, JobState};
use primecortex_orchestrate::{InMemoryJobStore, JobRegistry, JobStore, NewJob};
use primecortex_types::{ContentPart, Message, Role, Session};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Interactive terminal UI (`primecortex tui`): pure state machine,
/// thin ratatui rendering, async runtime wiring. See `tui::state`.
pub mod tui;

/// File name of the SQLite session database inside the data dir.
pub const SESSION_DB_NAME: &str = "primecortex.chat.db";
/// File name of the SQLite memory database inside the data dir.
pub const MEMORY_DB_NAME: &str = "primecortex.memory.db";
/// Folder (inside the data dir) holding one `<name>/SKILL.md` per skill.
pub const SKILLS_DIR_NAME: &str = "skills";
/// Durable schedule snapshot inside the data dir.
pub const SCHEDULE_FILE_NAME: &str = "schedule.json";

/// Resolve the data dir: explicit `--data-dir` wins, then
/// `$PRIMECORTEX_DATA_DIR`, then `$XDG_DATA_HOME/primecortex`, then
/// `./primecortex-data`.
///
/// Pure with respect to `explicit` (the caller overrides with a flag);
/// environment reading is isolated in [`data_dir_from_env`].
#[must_use]
pub fn resolve_data_dir(explicit: Option<&Path>, env_dir: Option<&Path>) -> PathBuf {
    if let Some(d) = explicit {
        return d.to_path_buf();
    }
    if let Some(d) = env_dir {
        return d.to_path_buf();
    }
    match std::env::var_os("XDG_DATA_HOME") {
        Some(base) if !base.is_empty() => PathBuf::from(base).join("primecortex"),
        _ => PathBuf::from("./primecortex-data"),
    }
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

/// Open (creating the parent dir first) the session store inside `data_dir`.
pub fn open_session_store(data_dir: &Path) -> anyhow::Result<Arc<SessionStore>> {
    ensure_dir(data_dir)?;
    SessionStore::open(data_dir.join(SESSION_DB_NAME))
        .map(Arc::new)
        .map_err(|e| anyhow::anyhow!("open session store: {e}"))
}

/// Open (creating the parent dir first) the memory store inside `data_dir`.
pub fn open_memory_store(data_dir: &Path) -> anyhow::Result<primecortex_memory::MemoryStore> {
    ensure_dir(data_dir)?;
    primecortex_memory::MemoryStore::open(data_dir.join(MEMORY_DB_NAME))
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
#[must_use]
pub fn render_transcript_json(session: &Session, messages: &[Message]) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "session": session,
        "messages": messages,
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
            let Some(pos) = haystack.to_lowercase().find(&needle) else {
                continue;
            };
            let start = haystack[..pos].rfind('\n').map_or(0, |i| i + 1);
            let end = haystack[pos..]
                .find('\n')
                .map_or(haystack.len(), |i| pos + i);
            hits.push(GrepHit {
                session_id: session.id.to_string(),
                title: title.clone(),
                index,
                role: role_label(message.role),
                snippet: haystack[start..end].trim().to_owned(),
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

/// One persisted job (mirror of the in-memory Job, serializable fields).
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
        }
    }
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

/// File-backed [`JobStore`] that delegates to an in-memory store and
/// rewrites `schedule.json` after every mutation.
pub struct FileJobStore {
    inner: InMemoryJobStore,
    path: PathBuf,
}

impl FileJobStore {
    /// Load the snapshot at `path` (missing file = empty store).
    pub fn load(path: &Path) -> anyhow::Result<Arc<Self>> {
        let inner = InMemoryJobStore::new();
        let store = Arc::new(Self {
            inner,
            path: path.to_path_buf(),
        });
        if path.is_file() {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
            let persisted: Vec<PersistedJob> = serde_json::from_str(&text)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?;
            for row in persisted {
                let job = row_to_job(&row)?;
                store
                    .inner
                    .insert(job)
                    .map_err(|e| anyhow::anyhow!("load schedule: {e}"))?;
            }
        }
        Ok(store)
    }

    fn persist(&self) -> Result<(), primecortex_orchestrate::ScheduleError> {
        let jobs: Vec<PersistedJob> = self
            .inner
            .list()
            .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?
            .iter()
            .map(PersistedJob::from_job)
            .collect();
        let text = serde_json::to_string_pretty(&jobs)
            .map_err(|e| primecortex_orchestrate::ScheduleError::Job(e.to_string()))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                primecortex_orchestrate::ScheduleError::Job(format!(
                    "create {}: {e}",
                    parent.display()
                ))
            })?;
        }
        std::fs::write(&self.path, text).map_err(|e| {
            primecortex_orchestrate::ScheduleError::Job(format!(
                "write {}: {e}",
                self.path.display()
            ))
        })?;
        Ok(())
    }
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
        created_at: chrono::Utc::now(),
    })
}

impl JobStore for FileJobStore {
    fn insert(&self, job: Job) -> primecortex_orchestrate::ScheduleResult<()> {
        self.inner.insert(job)?;
        self.persist()
    }

    fn get(&self, id: &str) -> primecortex_orchestrate::ScheduleResult<Option<Job>> {
        self.inner.get(id)
    }

    fn replace(&self, job: Job) -> primecortex_orchestrate::ScheduleResult<()> {
        self.inner.replace(job)?;
        self.persist()
    }

    fn remove(&self, id: &str) -> primecortex_orchestrate::ScheduleResult<bool> {
        let removed = self.inner.remove(id)?;
        self.persist()?;
        Ok(removed)
    }

    fn list(&self) -> primecortex_orchestrate::ScheduleResult<Vec<Job>> {
        self.inner.list()
    }

    fn record_run(
        &self,
        run: primecortex_orchestrate::RunRecord,
    ) -> primecortex_orchestrate::ScheduleResult<()> {
        // Run history is intentionally process-local today (the persisted
        // snapshot stores jobs only); record into the in-memory store so
        // the current process sees consistent history.
        self.inner.record_run(run)
    }

    fn runs_for(
        &self,
        id: &str,
    ) -> primecortex_orchestrate::ScheduleResult<Vec<primecortex_orchestrate::RunRecord>> {
        self.inner.runs_for(id)
    }
}

/// Open the job registry backed by `<data_dir>/schedule.json`.
pub fn open_job_registry(data_dir: &Path) -> anyhow::Result<JobRegistry> {
    ensure_dir(data_dir)?;
    let store = FileJobStore::load(&data_dir.join(SCHEDULE_FILE_NAME))?;
    Ok(JobRegistry::with_store(store))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn approval_answer_parsing() {
        assert!(parse_approval_answer(Some("y")));
        assert!(parse_approval_answer(Some(" Y ")));
        assert!(parse_approval_answer(Some("yes")));
        assert!(!parse_approval_answer(Some("")));
        assert!(!parse_approval_answer(Some("n")));
        assert!(!parse_approval_answer(None));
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
}
