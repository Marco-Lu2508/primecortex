//! SQLite session store: sessions + message transcripts (JSON round-trip).
//!
//! Lives in `primecortex-core` (not `primecortex-types`, which stays
//! sans-IO/serde-only, and not `primecortex-memory`, which owns FTS5
//! memory nodes): the Agent loop lives here, so persistence hooks stay
//! next to their consumer. Same `rusqlite` bundled pin as memory.
//!
//! Schema v1: `sessions(id, parent_id, title, state, provider, model, cwd,
//! created_at, updated_at)` + `messages(session_id, seq, payload_json)`.
//! Schema v2 (hardening): `sessions.wire_id` + the
//! [`acp_sessions`](https://sqlite.org/lang_createtable.html) mapping
//! table keyed by the ACP wire id, so the ACP server resolves
//! wire-id → stored session with an indexed O(1) lookup instead of
//! scanning the full session list per turn/load. The migration is
//! idempotent (`ALTER TABLE … ADD COLUMN` is probed via
//! `PRAGMA table_info`, tables via `IF NOT EXISTS`) and backfills
//! legacy rows whose title carries the old `acp:<wire-id>\u{1f}…`
//! marker, so pre-hardening databases keep working.
//! Messages are stored as exact `Message` JSON and replayed in `seq`
//! order. `resume` returns `(Session, Vec<Message>)`; `fork` copies the
//! transcript up to an index into a new session (original untouched).

use primecortex_types::{Message, PrimeCortexError, Result, Session, SessionId, SessionState};
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    parent_id TEXT,
    title TEXT,
    state TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    cwd TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS acp_sessions (
    wire_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS reflections (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    trigger TEXT NOT NULL,
    trigger_json TEXT NOT NULL DEFAULT '{}',
    text TEXT NOT NULL,
    evidence_json TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_reflections_session ON reflections (session_id, created_at DESC);
";

/// Idempotent v1 -> v2 migration: add the `wire_id` column when the
/// legacy schema lacks it, then backfill `acp_sessions` from legacy
/// title markers (`acp:<wire-id>\u{1f}…`).
fn migrate(conn: &Connection) -> Result<()> {
    let has_wire_id: bool = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(sessions)")
            .map_err(storage)?;
        let cols = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(storage)?;
        let mut found = false;
        for col in cols {
            if col.map_err(storage)? == "wire_id" {
                found = true;
            }
        }
        found
    };
    if !has_wire_id {
        conn.execute("ALTER TABLE sessions ADD COLUMN wire_id TEXT", [])
            .map_err(storage)?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_sessions_wire_id ON sessions (wire_id)",
        [],
    )
    .map_err(storage)?;
    // Schema v3: durable autonomy goal (additive, nullable).
    match conn.execute("ALTER TABLE sessions ADD COLUMN goal TEXT", []) {
        Ok(_) => {}
        Err(e) if e.to_string().contains("duplicate column") => {}
        Err(e) => return Err(storage(e)),
    }
    // Backfill: legacy ACP rows carry the wire id in the title marker.
    // `substr`/`instr` keep this in SQL (no full scan in Rust).
    conn.execute(
        "INSERT OR IGNORE INTO acp_sessions (wire_id, session_id)
         SELECT substr(title, 5, instr(substr(title, 5), char(31)) - 1), id
         FROM sessions
         WHERE title LIKE 'acp:%' || char(31) || '%'
           AND wire_id IS NULL",
        [],
    )
    .map_err(storage)?;
    conn.execute(
        "UPDATE sessions SET wire_id = (
             SELECT wire_id FROM acp_sessions WHERE acp_sessions.session_id = sessions.id
         )
         WHERE wire_id IS NULL
           AND EXISTS (SELECT 1 FROM acp_sessions WHERE acp_sessions.session_id = sessions.id)",
        [],
    )
    .map_err(storage)?;
    Ok(())
}

/// SQLite-backed session persistence.
pub struct SessionStore {
    conn: Mutex<Connection>,
}

impl SessionStore {
    /// Open (creating if needed) the store at `path`, or `:memory:`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn =
            Connection::open(path).map_err(|e| PrimeCortexError::Storage(format!("open: {e}")))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(storage)?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| PrimeCortexError::Storage(format!("schema: {e}")))?;
        migrate(&conn)?;
        // Additive migration for pre-trigger_json databases (idempotent).
        let _ = conn.execute(
            "ALTER TABLE reflections ADD COLUMN trigger_json TEXT NOT NULL DEFAULT '{}'",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Ephemeral in-memory store (tests, evals).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Insert or replace one session row and its full transcript.
    ///
    /// `messages` are stored in order (seq 0..n); the previous transcript
    /// for the session is replaced atomically. `updated_at` is refreshed
    /// to now unless the caller already set a newer value.
    pub fn save(&self, session: &Session, messages: &[Message]) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let now = chrono::Utc::now().timestamp();
        let updated = session.updated_at.max(now);
        let state = state_str(session.state);
        conn.execute(
            "INSERT INTO sessions (id, parent_id, title, state, provider, model, cwd, created_at, updated_at, goal)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, state = excluded.state,
                 provider = excluded.provider, model = excluded.model, cwd = excluded.cwd,
                 updated_at = excluded.updated_at, goal = excluded.goal",
            params![
                session.id.to_string(),
                session.title,
                state,
                session.provider,
                session.model,
                session.cwd,
                session.created_at,
                updated,
                session.goal,
            ],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session.id.to_string()],
        )
        .map_err(storage)?;
        for (seq, msg) in messages.iter().enumerate() {
            let payload = serde_json::to_string(msg)?;
            conn.execute(
                "INSERT INTO messages (session_id, seq, payload_json) VALUES (?1, ?2, ?3)",
                params![
                    session.id.to_string(),
                    i64::try_from(seq).unwrap_or(i64::MAX),
                    payload
                ],
            )
            .map_err(storage)?;
        }
        Ok(())
    }

    /// Load one session + transcript. `NotFound` when unknown.
    pub fn load(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let session = load_session(&conn, id)?;
        let messages = load_messages(&conn, id)?;
        Ok((session, messages))
    }

    /// List sessions, newest activity first.
    pub fn list(&self) -> Result<Vec<Session>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT id, parent_id, title, state, provider, model, cwd, created_at, updated_at, goal
                 FROM sessions ORDER BY updated_at DESC, created_at DESC",
            )
            .map_err(storage)?;
        let rows = stmt.query_map([], map_session_row).map_err(storage)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(storage)?);
        }
        Ok(out)
    }

    /// Resume = load (exists for call-site clarity: continue this session).
    pub fn resume(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        self.load(id)
    }

    /// Indexed O(1) lookup of the stored session for an ACP wire id
    /// (secondary index `acp_sessions` + `sessions.wire_id`).
    ///
    /// Returns `Ok(None)` when the wire id is unknown — the common
    /// "fresh session, no history yet" case, distinct from a storage
    /// failure. Legacy title-marker rows are backfilled by the
    /// migration at open, so they resolve here too.
    pub fn find_by_wire_id(&self, wire_id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let found: std::result::Result<String, rusqlite::Error> = conn.query_row(
            "SELECT session_id FROM acp_sessions WHERE wire_id = ?1",
            params![wire_id],
            |row| row.get(0),
        );
        let session_id = match found {
            Ok(sid) => sid,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(storage(e)),
        };
        let id = session_id
            .parse::<SessionId>()
            .map_err(|_| PrimeCortexError::Storage("corrupt acp_sessions.session_id".to_owned()))?;
        let session = load_session(&conn, id)?;
        let messages = load_messages(&conn, id)?;
        Ok(Some((session, messages)))
    }

    /// Record (or re-point) the wire-id → session mapping and stamp
    /// `sessions.wire_id` for the indexed column lookup.
    pub fn set_wire_id(&self, wire_id: &str, session_id: SessionId) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO acp_sessions (wire_id, session_id) VALUES (?1, ?2)
             ON CONFLICT(wire_id) DO UPDATE SET session_id = excluded.session_id",
            params![wire_id, session_id.to_string()],
        )
        .map_err(storage)?;
        conn.execute(
            "UPDATE sessions SET wire_id = ?1 WHERE id = ?2",
            params![wire_id, session_id.to_string()],
        )
        .map_err(storage)?;
        Ok(())
    }

    /// Ensure a persisted (possibly empty) session row exists for
    /// `wire_id`, creating + mapping a fresh draft session when none
    /// is known. This is the `session/new` persistence marker: an
    /// empty session survives a restart and `session/load` succeeds
    /// on it (empty history) instead of failing with `-32602`.
    ///
    /// Idempotent: an existing mapping (even with a non-empty
    /// transcript) is returned unchanged and never truncated.
    pub fn ensure_wire_session(&self, wire_id: &str, template: &Session) -> Result<Session> {
        if let Some((session, _)) = self.find_by_wire_id(wire_id)? {
            return Ok(session);
        }
        let mut session = template.clone();
        if wire_id.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "wire_id must not be empty".to_owned(),
            ));
        }
        session.title = Some(format!("acp:{wire_id}\u{1f}"));
        self.save(&session, &[])?;
        self.set_wire_id(wire_id, session.id)?;
        Ok(session)
    }

    /// Fork: create a new session copying the parent's transcript up to
    /// (and including) message index `up_to`. `up_to: None` copies all.
    /// Returns the new session + copied transcript; parent untouched.
    pub fn fork(&self, source: SessionId, up_to: Option<usize>) -> Result<(Session, Vec<Message>)> {
        let (mut parent, transcript) = self.load(source)?;
        let keep = up_to.map_or(transcript.len(), |n| {
            n.saturating_add(1).min(transcript.len())
        });
        let copied: Vec<Message> = transcript.into_iter().take(keep).collect();
        let now = chrono::Utc::now().timestamp();
        let child = Session {
            id: uuid::Uuid::new_v4(),
            title: parent.title.take().map(|t| format!("{t} (fork)")),
            state: SessionState::Idle,
            provider: parent.provider.clone(),
            model: parent.model.clone(),
            cwd: parent.cwd.clone(),
            created_at: now,
            updated_at: now,
            goal: parent.goal.clone(),
        };
        self.save_with_parent(&child, &copied, Some(source))?;
        Ok((child, copied))
    }

    /// Set (or replace) the durable autonomy goal of a session.
    /// `None`/empty clears it. The transcript is untouched.
    pub fn set_goal(&self, id: SessionId, goal: Option<String>) -> Result<Session> {
        let goal = goal.filter(|g| !g.trim().is_empty());
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let now = chrono::Utc::now().timestamp();
        let n = conn
            .execute(
                "UPDATE sessions SET goal = ?1, updated_at = ?2 WHERE id = ?3",
                params![goal, now, id.to_string()],
            )
            .map_err(storage)?;
        if n == 0 {
            return Err(PrimeCortexError::NotFound(format!("session {id}")));
        }
        drop(conn);
        let (session, _) = self.load(id)?;
        Ok(session)
    }

    /// Read the durable goal of a session (`Ok(None)` = no goal set).
    pub fn goal_of(&self, id: SessionId) -> Result<Option<String>> {
        let (session, _) = self.load(id)?;
        Ok(session.goal)
    }

    /// Persist one reflection (Reflexion buffer).
    pub fn add_reflection(&self, reflection: &crate::reflect::Reflection) -> Result<i64> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let evidence = serde_json::to_string(&reflection.evidence_ids)?;
        conn.execute(
            "INSERT INTO reflections (session_id, trigger, trigger_json, text, evidence_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                reflection.session_id,
                reflection.trigger.label(),
                reflection.trigger.to_json(),
                reflection.text,
                evidence,
                reflection.created_at,
            ],
        )
        .map_err(storage)?;
        Ok(conn.last_insert_rowid())
    }

    /// List reflections of one session (or all when `session_id` is
    /// empty), newest first, capped at `limit`.
    pub fn list_reflections(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::reflect::Reflection>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let limit = i64::try_from(limit.clamp(1, 200)).unwrap_or(200);
        let rows: Vec<(String, String, String, String, String, i64)> = {
            let mut stmt = if session_id.is_empty() {
                conn.prepare(
                    "SELECT session_id, trigger, trigger_json, text, evidence_json, created_at FROM reflections
                     ORDER BY created_at DESC, id DESC LIMIT ?1",
                )
                .map_err(storage)?
            } else {
                conn.prepare(
                    "SELECT session_id, trigger, trigger_json, text, evidence_json, created_at FROM reflections
                     WHERE session_id = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2",
                )
                .map_err(storage)?
            };
            let mapped = if session_id.is_empty() {
                stmt.query_map(params![limit], map_reflection_row)
            } else {
                stmt.query_map(params![session_id, limit], map_reflection_row)
            };
            let rows = mapped.map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            out
        };
        Ok(rows
            .into_iter()
            .map(
                |(sid, trigger, trigger_json, text, evidence_json, created_at)| {
                    crate::reflect::Reflection {
                        session_id: sid,
                        trigger: crate::reflect::ReflectionTrigger::from_json(
                            &trigger_json,
                            &trigger,
                        ),
                        text,
                        evidence_ids: serde_json::from_str(&evidence_json).unwrap_or_default(),
                        created_at,
                    }
                },
            )
            .collect())
    }

    /// Delete a session and its transcript. `NotFound` when unknown.
    pub fn delete(&self, id: SessionId) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![id.to_string()],
        )
        .map_err(storage)?;
        let n = conn
            .execute(
                "DELETE FROM sessions WHERE id = ?1",
                params![id.to_string()],
            )
            .map_err(storage)?;
        if n == 0 {
            return Err(PrimeCortexError::NotFound(format!("session {id}")));
        }
        Ok(())
    }

    fn save_with_parent(
        &self,
        session: &Session,
        messages: &[Message],
        parent: Option<SessionId>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO sessions (id, parent_id, title, state, provider, model, cwd, created_at, updated_at, goal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, state = excluded.state,
                 provider = excluded.provider, model = excluded.model, cwd = excluded.cwd,
                 updated_at = excluded.updated_at, goal = excluded.goal",
            params![
                session.id.to_string(),
                parent.map(|p| p.to_string()),
                session.title,
                state_str(session.state),
                session.provider,
                session.model,
                session.cwd,
                session.created_at,
                session.updated_at,
                session.goal,
            ],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session.id.to_string()],
        )
        .map_err(storage)?;
        for (seq, msg) in messages.iter().enumerate() {
            let payload = serde_json::to_string(msg)?;
            conn.execute(
                "INSERT INTO messages (session_id, seq, payload_json) VALUES (?1, ?2, ?3)",
                params![
                    session.id.to_string(),
                    i64::try_from(seq).unwrap_or(i64::MAX),
                    payload
                ],
            )
            .map_err(storage)?;
        }
        Ok(())
    }
}

fn map_reflection_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, String, String, String, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn storage(e: rusqlite::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(e.to_string())
}

type SessionRow = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    String,
    i64,
    i64,
    Option<String>,
);

fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let (id, _parent, title, state, provider, model, cwd, created, updated, goal): SessionRow = (
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    );
    let id = id
        .parse::<SessionId>()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(Session {
        id,
        title,
        state: state_from_str(&state),
        provider,
        model,
        cwd,
        created_at: created,
        updated_at: updated,
        goal,
    })
}

fn load_session(conn: &Connection, id: SessionId) -> Result<Session> {
    conn.query_row(
        "SELECT id, parent_id, title, state, provider, model, cwd, created_at, updated_at, goal
         FROM sessions WHERE id = ?1",
        params![id.to_string()],
        map_session_row,
    )
    .map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => PrimeCortexError::NotFound(format!("session {id}")),
        other => storage(other),
    })
}

fn load_messages(conn: &Connection, id: SessionId) -> Result<Vec<Message>> {
    let mut stmt = conn
        .prepare("SELECT payload_json FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
        .map_err(storage)?;
    let rows = stmt
        .query_map(params![id.to_string()], |r| r.get::<_, String>(0))
        .map_err(storage)?;
    let mut out = Vec::new();
    for r in rows {
        let payload = r.map_err(storage)?;
        out.push(serde_json::from_str::<Message>(&payload)?);
    }
    Ok(out)
}

fn state_str(s: SessionState) -> &'static str {
    match s {
        SessionState::Draft => "draft",
        SessionState::Running => "running",
        SessionState::AwaitingInput => "awaiting_input",
        SessionState::Idle => "idle",
        SessionState::Failed => "failed",
        SessionState::Closed => "closed",
    }
}

fn state_from_str(s: &str) -> SessionState {
    match s {
        "running" => SessionState::Running,
        "awaiting_input" => SessionState::AwaitingInput,
        "idle" => SessionState::Idle,
        "failed" => SessionState::Failed,
        "closed" => SessionState::Closed,
        _ => SessionState::Draft,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::{ContentPart, Role};

    fn session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn transcript() -> Vec<Message> {
        use serde_json::json;
        vec![
            Message::user("hello"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::Text {
                        text: "hi there".into(),
                    },
                    ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "fs.read".into(),
                        arguments: json!({"path": "a.txt"}),
                    },
                    ContentPart::Thinking {
                        text: "reasoning".into(),
                    },
                ],
            },
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "fs.read".into(),
                    content: json!({"ok": true}),
                    is_error: false,
                }],
            },
            Message::user("thanks"),
        ]
    }

    #[test]
    fn roundtrip_preserves_exact_messages() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (loaded, back) = store.load(s.id).expect("load");
        assert_eq!(loaded.id, s.id);
        assert_eq!(loaded.provider, "fake");
        assert_eq!(back, msgs, "message JSON must round-trip exactly");
    }

    #[test]
    fn save_replaces_transcript() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        store.save(&s, &transcript()).expect("save1");
        store
            .save(&s, &[Message::user("only this")])
            .expect("save2");
        let (_, back) = store.load(s.id).expect("load");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].plain_text(), "only this");
    }

    #[test]
    fn list_orders_newest_first_and_delete_removes() {
        let store = SessionStore::in_memory().expect("store");
        let a = session();
        let mut b = session();
        b.updated_at = a.updated_at + 10;
        store.save(&a, &[]).expect("save a");
        store.save(&b, &[]).expect("save b");
        let listed = store.list().expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, b.id);
        store.delete(a.id).expect("delete");
        assert_eq!(store.list().expect("list").len(), 1);
        assert!(matches!(
            store.load(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.delete(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    #[test]
    fn fork_copies_prefix_and_leaves_parent_untouched() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (child, copied) = store.fork(s.id, Some(1)).expect("fork");
        assert_ne!(child.id, s.id);
        assert_eq!(copied.len(), 2);
        assert_eq!(copied, msgs[..2].to_vec());
        let (_, parent_back) = store.load(s.id).expect("load parent");
        assert_eq!(parent_back, msgs, "parent must be untouched");
        let (_, child_back) = store.load(child.id).expect("load child");
        assert_eq!(child_back, copied);
        // Fork without index copies everything.
        let (_, full) = store.fork(s.id, None).expect("fork full");
        assert_eq!(full.len(), msgs.len());
        // Index past the end clamps to the full transcript.
        let (_, clamped) = store.fork(s.id, Some(999)).expect("fork clamp");
        assert_eq!(clamped.len(), msgs.len());
    }

    #[test]
    fn resume_unknown_is_not_found() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.resume(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    #[test]
    fn persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "pc-session-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = session();
        let msgs = transcript();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &msgs).expect("save");
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let (_, back) = store.load(s.id).expect("load");
            assert_eq!(back, msgs);
        }
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn wire_id_index_roundtrip_and_empty_session() {
        let store = SessionStore::in_memory().expect("store");
        // Unknown wire id -> Ok(None), not an error.
        assert!(store.find_by_wire_id("nope").expect("lookup").is_none());

        // Empty marker session (session/new before any prompt).
        let template = session();
        let created = store
            .ensure_wire_session("pc-empty", &template)
            .expect("ensure");
        let (back, msgs) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, created.id);
        assert!(msgs.is_empty(), "empty session has no transcript yet");

        // Idempotent: second ensure returns the same row, no truncation.
        store.save(&created, &[Message::user("hi")]).expect("save");
        let again = store
            .ensure_wire_session("pc-empty", &session())
            .expect("ensure again");
        assert_eq!(again.id, created.id);
        let (_, msgs) = store.load(created.id).expect("load");
        assert_eq!(msgs.len(), 1, "ensure must never truncate history");

        // set_wire_id re-points the mapping (persist_turn path).
        let other = session();
        store.save(&other, &[]).expect("save other");
        store.set_wire_id("pc-empty", other.id).expect("repoint");
        let (back, _) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, other.id);
    }

    #[test]
    fn legacy_title_marker_is_backfilled_on_open() {
        // Build a v1-shaped DB by hand (no wire_id column, no
        // acp_sessions table) with a legacy ACP title marker, then
        // reopen through SessionStore: migration must backfill.
        let dir = std::env::temp_dir().join(format!(
            "pc-session-legacy-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        {
            let conn = Connection::open(&dir).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, parent_id TEXT, title TEXT,
                    state TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                    cwd TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE messages (
                    session_id TEXT NOT NULL, seq INTEGER NOT NULL,
                    payload_json TEXT NOT NULL, PRIMARY KEY (session_id, seq)
                 );",
            )
            .expect("v1 schema");
            let id = uuid::Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO sessions VALUES (?1, NULL, ?2, 'idle', 'fake', 'm', '/tmp', 1, 1)",
                params![id, "acp:pc-legacy\u{1f}hello"],
            )
            .expect("insert legacy row");
        }
        let store = SessionStore::open(&dir).expect("migrating open");
        let (found, msgs) = store
            .find_by_wire_id("pc-legacy")
            .expect("lookup")
            .expect("legacy row backfilled into the index");
        assert_eq!(found.provider, "fake");
        assert!(msgs.is_empty());
        // Migration is idempotent: reopening again still works.
        let store2 = SessionStore::open(&dir).expect("second open");
        assert!(
            store2
                .find_by_wire_id("pc-legacy")
                .expect("lookup")
                .is_some()
        );
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod goal_tests {
    use super::*;

    fn goal_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    #[test]
    fn goal_persists_show_and_clear() {
        let store = SessionStore::in_memory().expect("store");
        let s = goal_session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        assert_eq!(store.goal_of(s.id).expect("goal").as_deref(), None);
        store
            .set_goal(s.id, Some("ship the release checklist".to_owned()))
            .expect("set goal");
        assert_eq!(
            store.goal_of(s.id).expect("goal").as_deref(),
            Some("ship the release checklist")
        );
        let (loaded, _) = store.load(s.id).expect("load");
        assert_eq!(loaded.goal.as_deref(), Some("ship the release checklist"));
        store.set_goal(s.id, None).expect("clear");
        assert_eq!(store.goal_of(s.id).expect("goal"), None);
        // Unknown session is a loud NotFound, never a silent create.
        assert!(
            store
                .set_goal(uuid::Uuid::new_v4(), Some("x".to_owned()))
                .is_err()
        );
    }

    #[test]
    fn goal_survives_reopen_and_fork_copies_it() {
        let dir = std::env::temp_dir().join(format!("pc-goal-test-{}.db", std::process::id()));
        let s = goal_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            store
                .set_goal(s.id, Some("durable goal".to_owned()))
                .expect("set goal");
            let (child, _) = store.fork(s.id, None).expect("fork");
            assert_eq!(child.goal.as_deref(), Some("durable goal"));
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            assert_eq!(
                store.goal_of(s.id).expect("goal").as_deref(),
                Some("durable goal")
            );
        }
        let _ = std::fs::remove_file(&dir);
    }
}
