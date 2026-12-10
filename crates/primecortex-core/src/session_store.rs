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
//!
//! Full-text search: `session_messages_fts` is a standalone FTS5 table
//! `(session_id, message_id, role, text)` with only `text` indexed (the
//! other columns are metadata for filtering/snippets). It is kept in
//! sync by the save/delete paths (transcript replace = delete + insert
//! of the session's FTS rows), and backfilled at open when the FTS table
//! is empty but `messages` rows exist (pre-FTS databases). Query terms
//! are double-quoted (same pattern as `primecortex-memory`'s
//! `fts_match_query`) so user input can never inject FTS5 syntax.
//!
//! Append-only tool-effect ledger (`tool_effects`, additive table):
//! for every dispatched tool whose definition sets `mutates`, the
//! agent loop writes a `pending` row (one SQLite transaction, hash
//! chained to the session's previous entry) BEFORE the tool runs,
//! then finalizes it to `completed`/`failed` with the result hash
//! after execution — the pending row is committed before the effect,
//! so a crash mid-tool leaves a visible `pending` marker instead of
//! silence about whether the effect ran. `effect_key` is the
//! deterministic `session:turn:toolcall-index` (see `agent.rs`): a
//! retry that regenerates a key already present is refused, never
//! silently re-executed. Honest limits: one transaction per entry
//! under the store mutex — no WAL/synchronous tuning is promised
//! beyond SQLite defaults, and the hash chain is tamper-evidence
//! (detects edits/corruption after the fact), not authenticity (it
//! is not a signature). `fork` does not copy ledger rows: the child
//! starts its own chain at the genesis hash. Only tools the agent
//! actually dispatches are logged (denied/hook-blocked/not-approved
//! and read-only tools never appear), and the log is only as honest
//! as each tool's `mutates` flag.

use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, Session, SessionId, SessionState,
};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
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
CREATE TABLE IF NOT EXISTS tool_effects (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    turn_index INTEGER NOT NULL,
    effect_key TEXT NOT NULL UNIQUE,
    tool TEXT NOT NULL,
    args_hash TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'failed')),
    result_hash TEXT,
    prev_hash TEXT NOT NULL,
    hash TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tool_effects_session ON tool_effects (session_id, seq);
CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts
    USING fts5(session_id UNINDEXED, message_id UNINDEXED, role UNINDEXED, text);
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

/// One FTS5 hit: a single message in some session, BM25-ranked by
/// [`SessionStore::search_messages`]. `message_id` is the message's
/// 0-based index (`seq`) inside its session transcript, `snippet`
/// carries FTS5 `[…]` highlight markers around the matched terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHit {
    /// Owning session.
    pub session_id: SessionId,
    /// Session title (`None` = untitled).
    pub title: Option<String>,
    /// 0-based message index within the session transcript.
    pub message_id: i64,
    /// Author role of the matching message.
    pub role: Role,
    /// Highlighted snippet around the match (`[…]` marks matched terms).
    pub snippet: String,
    /// Owning session's last-activity timestamp.
    pub updated_at: i64,
}

/// `prev_hash` of the first ledger entry of every session (64 zeros).
pub const LEDGER_GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// Ledger status written before a mutating tool is dispatched.
pub const TOOL_EFFECT_PENDING: &str = "pending";
/// Ledger status after a dispatched tool returned without error.
pub const TOOL_EFFECT_COMPLETED: &str = "completed";
/// Ledger status after a dispatched tool returned an error.
pub const TOOL_EFFECT_FAILED: &str = "failed";

/// SHA-256 hex digest of `text` — the ledger's hash primitive for
/// argument/result fingerprints (see [`ledger_text_hash`] callers in
/// `agent.rs`) and the chain hash itself.
#[must_use]
pub fn ledger_text_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Chain hash of one ledger entry over its CURRENT fields:
/// `sha256("pc-tool-effect-v1" ‖ prev ‖ session ‖ effect_key ‖ turn ‖
/// tool ‖ args_hash ‖ status ‖ result_hash-or-empty)` with `\u{1f}`
/// field separators. Finalizing an entry (pending → completed/failed)
/// recomputes this hash in the same transaction, so editing any
/// stored field after the fact breaks [`SessionStore::ledger_verify`].
fn ledger_entry_hash(entry: &LedgerEntry) -> String {
    let material = format!(
        "pc-tool-effect-v1\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        entry.prev_hash,
        entry.session_id,
        entry.effect_key,
        entry.turn_index,
        entry.tool,
        entry.args_hash,
        entry.status,
        entry.result_hash.as_deref().unwrap_or("")
    );
    ledger_text_hash(&material)
}

/// One append-only tool-effect ledger row (see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    /// Global autoincrement position (chain order within a session).
    pub seq: i64,
    /// Owning session id (string form; rows may predate the session
    /// row's first save — see [`SessionStore::ledger_begin`]).
    pub session_id: String,
    /// 1-based user-turn index within the session + 0-based mutating
    /// tool-call index in the effect key derive the call's slot.
    pub turn_index: i64,
    /// Deterministic `session:turn:toolcall-index`, unique.
    pub effect_key: String,
    /// Tool name as dispatched.
    pub tool: String,
    /// SHA-256 hex of the canonical JSON arguments text.
    pub args_hash: String,
    /// `pending` | `completed` | `failed`.
    pub status: String,
    /// SHA-256 hex of the result content text (`None` while pending).
    pub result_hash: Option<String>,
    /// Previous entry's `hash` for this session (genesis for seq 1).
    pub prev_hash: String,
    /// Chain hash over the entry's current fields (see fn docs).
    pub hash: String,
    /// Unix seconds when the pending row was written.
    pub created_at: i64,
}

/// Result of [`SessionStore::ledger_verify`]: the chain verdict plus
/// the crash-suspect leftovers. A `pending` entry does NOT break the
/// chain — it means the writer died (or completion failed) between
/// dispatch and finalization, so whether that effect ran is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerVerifyReport {
    /// `true` when every entry's `prev_hash` links to its predecessor
    /// and every `hash` recomputes from the stored fields.
    pub chain_ok: bool,
    /// Entries checked (whole session chain).
    pub checked: usize,
    /// First `seq` failing linkage or hash recomputation, if any.
    pub broken_seq: Option<i64>,
    /// `seq`s still `pending` (crash suspects), in chain order.
    pub pending_seqs: Vec<i64>,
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
        // Backfill the FTS index for pre-FTS databases (idempotent,
        // count-checked: only when the FTS table is empty but messages
        // exist — steady state writes keep it in sync via save paths).
        backfill_session_fts(&conn)?;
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
        sync_session_fts(&conn, &session.id.to_string(), messages)?;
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

    /// List sessions with their parent link, newest activity first
    /// (same order as [`SessionStore::list`]). `parent_id` comes from
    /// the `sessions.parent_id` column (`fork` sets it); roots and
    /// rows whose parent no longer exists carry `None`/a dangling id
    /// respectively — callers building a tree treat both as roots.
    pub fn list_with_parent(&self) -> Result<Vec<(Session, Option<SessionId>)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT id, parent_id, title, state, provider, model, cwd, created_at, updated_at, goal
                 FROM sessions ORDER BY updated_at DESC, created_at DESC",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map([], |row| {
                let parent: Option<String> = row.get(1)?;
                let session = map_session_row(row)?;
                let parent_id = parent.and_then(|p| p.parse::<SessionId>().ok());
                Ok((session, parent_id))
            })
            .map_err(storage)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(storage)?);
        }
        Ok(out)
    }

    /// Full-text search over every session's messages (FTS5), ranked by
    /// BM25 (best first) with `[…]`-highlighted snippets. `query` terms
    /// are double-quoted before building the MATCH expression, so FTS5
    /// operators in user input stay literal text, never syntax. An
    /// effectively-empty query (or `limit == 0`, or an empty
    /// `role_filter`) yields an empty result. `role_filter = None`
    /// searches all roles.
    pub fn search_messages(
        &self,
        query: &str,
        limit: usize,
        role_filter: Option<&[Role]>,
    ) -> Result<Vec<SessionHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(roles) = role_filter
            && roles.is_empty()
        {
            return Ok(Vec::new());
        }
        let Some(match_expr) = fts_match_query(query) else {
            return Ok(Vec::new());
        };
        let allowed = |role: Role| -> i64 {
            match role_filter {
                Some(roles) => i64::from(roles.contains(&role)),
                None => 1,
            }
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT session_messages_fts.session_id, s.title,
                        session_messages_fts.message_id, session_messages_fts.role,
                        snippet(session_messages_fts, 3, '[', ']', '…', 16),
                        s.updated_at
                 FROM session_messages_fts
                 JOIN sessions s ON s.id = session_messages_fts.session_id
                 WHERE session_messages_fts MATCH ?1
                   AND (?2 = 1 OR session_messages_fts.role <> 'system')
                   AND (?3 = 1 OR session_messages_fts.role <> 'user')
                   AND (?4 = 1 OR session_messages_fts.role <> 'assistant')
                   AND (?5 = 1 OR session_messages_fts.role <> 'tool')
                 ORDER BY bm25(session_messages_fts) ASC
                 LIMIT ?6",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(
                params![
                    match_expr,
                    allowed(Role::System),
                    allowed(Role::User),
                    allowed(Role::Assistant),
                    allowed(Role::Tool),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                |row| {
                    let session_id: String = row.get(0)?;
                    let message_id: String = row.get(2)?;
                    let role: String = row.get(3)?;
                    let snippet: String = row.get(4)?;
                    Ok(SessionHit {
                        session_id: session_id
                            .parse::<SessionId>()
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        title: row.get(1)?,
                        message_id: message_id.parse::<i64>().unwrap_or(-1),
                        role: role_from_str(&role),
                        snippet: snippet.trim_end_matches('\n').to_owned(),
                        updated_at: row.get(5)?,
                    })
                },
            )
            .map_err(storage)?;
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

    /// Begin one tool effect: insert the `pending` ledger row in a
    /// single transaction, chained to the session's previous entry.
    /// Callers must write this BEFORE dispatching the mutating tool.
    ///
    /// Returns `(entry, true)` for a fresh row. When `effect_key`
    /// already exists (a retry regenerating the deterministic key),
    /// returns `(existing, false)` and writes nothing — the caller
    /// must refuse to re-execute rather than guess the outcome.
    /// The session row need not exist yet (the agent ledgers mid-turn,
    /// before the sink's first save).
    pub fn ledger_begin(
        &self,
        session_id: &str,
        turn_index: i64,
        effect_key: &str,
        tool: &str,
        args_hash: &str,
    ) -> Result<(LedgerEntry, bool)> {
        for (label, value) in [
            ("session_id", session_id),
            ("effect_key", effect_key),
            ("tool", tool),
            ("args_hash", args_hash),
        ] {
            if value.trim().is_empty() {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "ledger_begin: {label} must not be empty"
                )));
            }
        }
        if turn_index < 0 {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_begin: turn_index must be >= 0".to_owned(),
            ));
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction().map_err(storage)?;
        if let Some(existing) = ledger_entry_by_key(&tx, effect_key)? {
            return Ok((existing, false));
        }
        let prev_hash: String = tx
            .query_row(
                "SELECT hash FROM tool_effects WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| LEDGER_GENESIS_HASH.to_owned());
        let created_at = chrono::Utc::now().timestamp();
        let mut entry = LedgerEntry {
            seq: 0, // assigned by the INSERT below
            session_id: session_id.to_owned(),
            turn_index,
            effect_key: effect_key.to_owned(),
            tool: tool.to_owned(),
            args_hash: args_hash.to_owned(),
            status: TOOL_EFFECT_PENDING.to_owned(),
            result_hash: None,
            prev_hash,
            hash: String::new(), // not part of its own hash material
            created_at,
        };
        entry.hash = ledger_entry_hash(&entry);
        tx.execute(
            "INSERT INTO tool_effects (session_id, turn_index, effect_key, tool, args_hash, status, result_hash, prev_hash, hash, created_at)\
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9)",
            params![
                entry.session_id,
                entry.turn_index,
                entry.effect_key,
                entry.tool,
                entry.args_hash,
                entry.status,
                entry.prev_hash,
                entry.hash,
                entry.created_at
            ],
        )
        .map_err(storage)?;
        entry.seq = tx.last_insert_rowid();
        tx.commit().map_err(storage)?;
        Ok((entry, true))
    }

    /// Finalize one ledger entry after its tool ran: set `status`
    /// (`completed` | `failed`) and `result_hash`, recomputing the
    /// chain hash in the same transaction. Re-finalizing with the
    /// identical outcome is idempotent; a conflicting outcome for an
    /// already-final entry is an error, never a silent rewrite.
    pub fn ledger_complete(
        &self,
        effect_key: &str,
        status: &str,
        result_hash: &str,
    ) -> Result<LedgerEntry> {
        if !matches!(status, TOOL_EFFECT_COMPLETED | TOOL_EFFECT_FAILED) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "ledger_complete: status must be completed|failed, got {status:?}"
            )));
        }
        if effect_key.trim().is_empty() || result_hash.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_complete: effect_key and result_hash must not be empty".to_owned(),
            ));
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction().map_err(storage)?;
        let mut entry = ledger_entry_by_key(&tx, effect_key)?
            .ok_or_else(|| PrimeCortexError::NotFound(format!("tool effect {effect_key}")))?;
        if entry.status == status && entry.result_hash.as_deref() == Some(result_hash) {
            return Ok(entry); // identical re-finalization: idempotent no-op
        }
        if entry.status != TOOL_EFFECT_PENDING {
            return Err(PrimeCortexError::InvalidInput(format!(
                "tool effect {effect_key} already finalized as {} with a different outcome",
                entry.status
            )));
        }
        entry.status = status.to_owned();
        entry.result_hash = Some(result_hash.to_owned());
        entry.hash = ledger_entry_hash(&entry);
        tx.execute(
            "UPDATE tool_effects SET status = ?1, result_hash = ?2, hash = ?3 WHERE effect_key = ?4",
            params![entry.status, entry.result_hash, entry.hash, entry.effect_key],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
        Ok(entry)
    }

    /// Ledger entries of one session in chain order (oldest first),
    /// capped at `limit` (`0` = empty). `NotFound` for unknown sessions.
    pub fn ledger_entries(&self, session: SessionId, limit: usize) -> Result<Vec<LedgerEntry>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        load_session(&conn, session)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit.min(100_000)).unwrap_or(100_000);
        ledger_entries_locked(&conn, &session.to_string(), limit)
    }

    /// Verify one session's ledger: walk the whole chain checking
    /// `prev_hash` linkage and recomputing every entry hash from its
    /// stored fields, and collect still-`pending` seqs (crash
    /// suspects — a pending row proves the intent was logged, not
    /// whether the effect ran). `NotFound` for unknown sessions.
    pub fn ledger_verify(&self, session: SessionId) -> Result<LedgerVerifyReport> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        load_session(&conn, session)?;
        let entries = ledger_entries_locked(&conn, &session.to_string(), 100_000)?;
        let mut report = LedgerVerifyReport {
            chain_ok: true,
            checked: entries.len(),
            broken_seq: None,
            pending_seqs: Vec::new(),
        };
        let mut expected_prev = LEDGER_GENESIS_HASH.to_owned();
        for entry in &entries {
            let recomputed = ledger_entry_hash(entry);
            if report.broken_seq.is_none()
                && (entry.prev_hash != expected_prev || recomputed != entry.hash)
            {
                report.broken_seq = Some(entry.seq);
                report.chain_ok = false;
            }
            if entry.status == TOOL_EFFECT_PENDING {
                report.pending_seqs.push(entry.seq);
            }
            expected_prev.clone_from(&entry.hash);
        }
        Ok(report)
    }

    /// Delete a session and its transcript. `NotFound` when unknown.
    pub fn delete(&self, id: SessionId) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM session_messages_fts WHERE session_id = ?1",
            params![id.to_string()],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM acp_sessions WHERE session_id = ?1",
            params![id.to_string()],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![id.to_string()],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM tool_effects WHERE session_id = ?1",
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
        sync_session_fts(&conn, &session.id.to_string(), messages)?;
        Ok(())
    }
}

/// Searchable plain text of a message for the FTS index: text +
/// thinking payloads, tool-call names/arguments and tool-result
/// names/payloads (mirrors the CLI's `message_search_text` haystack so
/// FTS and the substring fallback see the same text).
fn message_search_text(message: &Message) -> String {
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

fn role_str(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn role_from_str(s: &str) -> Role {
    match s {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    }
}

/// FTS5 MATCH expression for a free-text query: each term quoted (so
/// user input can never inject FTS5 syntax), joined with OR. Same
/// pattern as `primecortex-memory`'s `fts_match_query` (core does not
/// depend on the memory crate, so the pattern is kept locally).
/// Returns `None` for an effectively-empty query.
fn fts_match_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', " ")))
        .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

/// Replace one session's FTS rows with rows for `messages` (called by
/// every save path after the transcript rows are rewritten).
fn sync_session_fts(conn: &Connection, session_id: &str, messages: &[Message]) -> Result<()> {
    conn.execute(
        "DELETE FROM session_messages_fts WHERE session_id = ?1",
        params![session_id],
    )
    .map_err(storage)?;
    for (seq, msg) in messages.iter().enumerate() {
        let text = message_search_text(msg);
        if text.trim().is_empty() {
            continue;
        }
        conn.execute(
            "INSERT INTO session_messages_fts (session_id, message_id, role, text)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                session_id,
                i64::try_from(seq).unwrap_or(i64::MAX).to_string(),
                role_str(msg.role),
                text,
            ],
        )
        .map_err(storage)?;
    }
    Ok(())
}

/// Backfill the FTS index from `messages` when the FTS table is empty
/// but message rows exist (pre-FTS databases, or a manually cleared
/// index). Count-checked and idempotent: a non-empty FTS table is
/// left untouched, steady-state writes keep it in sync via save paths.
fn backfill_session_fts(conn: &Connection) -> Result<()> {
    let msg_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .map_err(storage)?;
    if msg_count == 0 {
        return Ok(());
    }
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_messages_fts", [], |r| {
            r.get(0)
        })
        .map_err(storage)?;
    if fts_count > 0 {
        return Ok(());
    }
    let rows: Vec<(String, i64, String)> = {
        let mut stmt = conn
            .prepare("SELECT session_id, seq, payload_json FROM messages ORDER BY session_id, seq")
            .map_err(storage)?;
        let mapped = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(storage)?;
        mapped
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for (session_id, seq, payload) in &rows {
        let msg: Message = serde_json::from_str(payload)?;
        let text = message_search_text(&msg);
        if text.trim().is_empty() {
            continue;
        }
        conn.execute(
            "INSERT INTO session_messages_fts (session_id, message_id, role, text)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, seq.to_string(), role_str(msg.role), text,],
        )
        .map_err(storage)?;
    }
    Ok(())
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

const LEDGER_COLUMNS: &str = "seq, session_id, turn_index, effect_key, tool, args_hash, status, result_hash, prev_hash, hash, created_at";

fn map_ledger_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LedgerEntry> {
    Ok(LedgerEntry {
        seq: row.get(0)?,
        session_id: row.get(1)?,
        turn_index: row.get(2)?,
        effect_key: row.get(3)?,
        tool: row.get(4)?,
        args_hash: row.get(5)?,
        status: row.get(6)?,
        result_hash: row.get(7)?,
        prev_hash: row.get(8)?,
        hash: row.get(9)?,
        created_at: row.get(10)?,
    })
}

fn ledger_entry_by_key(conn: &Connection, effect_key: &str) -> Result<Option<LedgerEntry>> {
    let found = conn.query_row(
        &format!("SELECT {LEDGER_COLUMNS} FROM tool_effects WHERE effect_key = ?1"),
        params![effect_key],
        map_ledger_row,
    );
    match found {
        Ok(entry) => Ok(Some(entry)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(storage(e)),
    }
}

fn ledger_entries_locked(
    conn: &Connection,
    session_id: &str,
    limit: i64,
) -> Result<Vec<LedgerEntry>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {LEDGER_COLUMNS} FROM tool_effects WHERE session_id = ?1 ORDER BY seq ASC LIMIT ?2"
        ))
        .map_err(storage)?;
    let rows = stmt
        .query_map(params![session_id, limit], map_ledger_row)
        .map_err(storage)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(storage)?);
    }
    Ok(out)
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

#[cfg(test)]
mod fts_tests {
    use super::*;
    use primecortex_types::ContentPart;

    fn titled(title: &str) -> Session {
        let mut s = Session::new_draft("fake", "fake-model", "/tmp");
        s.title = Some(title.to_owned());
        s
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    #[test]
    fn search_finds_second_session_with_highlight_role_filter_and_safe_query() {
        let store = SessionStore::in_memory().expect("store");
        let a = titled("alpha");
        let b = titled("beta");
        store
            .save(
                &a,
                &[
                    Message::user("plain opening"),
                    assistant("the lantern is lit"),
                ],
            )
            .expect("save a");
        store
            .save(
                &b,
                &[
                    Message::user("follow the zenith lantern"),
                    assistant("zenith noted"),
                ],
            )
            .expect("save b");

        // The zenith hits live in the second session only.
        let hits = store.search_messages("zenith", 10, None).expect("search");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == b.id));
        assert!(hits.iter().all(|h| h.title.as_deref() == Some("beta")));
        let user_hit = hits
            .iter()
            .find(|h| h.role == Role::User)
            .expect("user hit");
        assert_eq!(user_hit.message_id, 0);
        assert!(
            user_hit.snippet.contains("[zenith]"),
            "snippet must carry highlight markers, got: {}",
            user_hit.snippet
        );
        assert!(user_hit.updated_at >= b.updated_at);
        assert!(hits.iter().any(|h| h.role == Role::Assistant));

        // Role filter narrows to exactly one role.
        let only_user = store
            .search_messages("zenith", 10, Some(&[Role::User]))
            .expect("search user");
        assert_eq!(only_user.len(), 1);
        assert_eq!(only_user[0].role, Role::User);
        let only_asst = store
            .search_messages("lantern", 10, Some(&[Role::Assistant]))
            .expect("search assistant");
        assert_eq!(only_asst.len(), 1);
        assert_eq!(only_asst[0].session_id, a.id);
        assert_eq!(only_asst[0].message_id, 1);

        // Effectively-empty queries and limit 0 yield nothing.
        assert!(
            store
                .search_messages("", 10, None)
                .expect("empty query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("   ", 10, None)
                .expect("blank query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("zenith", 0, None)
                .expect("zero limit")
                .is_empty()
        );

        // FTS5-shaped injection input stays literal quoted terms: no
        // error, no bare-operator semantics.
        let inj = store
            .search_messages("\" OR session_id:*", 10, None)
            .expect("injection-shaped query must not error");
        assert!(inj.iter().all(|h| !h.snippet.is_empty()));
    }

    #[test]
    fn fts_rows_follow_transcript_replace_and_delete() {
        let store = SessionStore::in_memory().expect("store");
        let s = titled("replaceable");
        store
            .save(&s, &[Message::user("quixotic first draft")])
            .expect("save1");
        assert_eq!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s1")
                .len(),
            1
        );
        // Transcript replace: old terms die, new terms index at seq 0.
        store
            .save(&s, &[Message::user("replaced entirely")])
            .expect("save2");
        assert!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s2")
                .is_empty()
        );
        let hits = store.search_messages("replaced", 10, None).expect("s3");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, 0);
        // Delete removes the session's FTS rows too.
        store.delete(s.id).expect("delete");
        assert!(
            store
                .search_messages("replaced", 10, None)
                .expect("s4")
                .is_empty()
        );
    }

    #[test]
    fn backfill_after_manual_fts_clear_on_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "pc-fts-backfill-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = titled("backfill");
        {
            let store = SessionStore::open(&dir).expect("open");
            store
                .save(&s, &[Message::user("backfillme please")])
                .expect("save");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search before clear")
                    .len(),
                1
            );
        }
        // Manually empty the FTS table (simulates a pre-FTS-era index
        // loss): reopen must backfill from `messages`.
        {
            let raw = Connection::open(&dir).expect("raw open");
            raw.execute("DELETE FROM session_messages_fts", [])
                .expect("clear fts");
            let count: i64 = raw
                .query_row("SELECT COUNT(*) FROM session_messages_fts", [], |r| {
                    r.get(0)
                })
                .expect("count");
            assert_eq!(count, 0);
        }
        {
            let store = SessionStore::open(&dir).expect("reopen backfills");
            let hits = store
                .search_messages("backfillme", 10, None)
                .expect("search after backfill");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, s.id);
        }
        // Idempotent: a second reopen neither duplicates nor loses rows.
        {
            let store = SessionStore::open(&dir).expect("second reopen");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search again")
                    .len(),
                1
            );
        }
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    fn ledger_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn begin(
        store: &SessionStore,
        s: &Session,
        turn: i64,
        idx: i64,
        tool: &str,
    ) -> (LedgerEntry, bool) {
        let key = format!("{}:{turn}:{idx}", s.id);
        let args = ledger_text_hash(&format!(r#"{{"path":"{tool}-{idx}"}}"#));
        store
            .ledger_begin(&s.id.to_string(), turn, &key, tool, &args)
            .expect("ledger_begin")
    }

    #[test]
    fn chain_begin_complete_verify_ok_and_pending_visible() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[Message::user("hi")]).expect("save");

        // Empty chain verifies clean.
        let report = store.ledger_verify(s.id).expect("verify empty");
        assert!(report.chain_ok && report.checked == 0 && report.pending_seqs.is_empty());

        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        assert_eq!(e1.status, TOOL_EFFECT_PENDING);
        assert_eq!(e1.prev_hash, LEDGER_GENESIS_HASH);
        assert_eq!(e1.hash.len(), 64);
        assert!(e1.hash.chars().all(|c| c.is_ascii_hexdigit()));

        // Kill-9 simulation: writer dies after pending, before complete.
        // Chain is intact but the entry must surface as pending.
        let report = store.ledger_verify(s.id).expect("verify pending");
        assert!(report.chain_ok, "pending does not break the chain");
        assert_eq!(report.checked, 1);
        assert_eq!(report.pending_seqs, vec![e1.seq]);

        let done = store
            .ledger_complete(
                &e1.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok-1"),
            )
            .expect("complete 1");
        assert_ne!(done.hash, e1.hash, "finalization recomputes the hash");

        let (e2, created) = begin(&store, &s, 1, 1, "fs.edit");
        assert!(created);
        assert_eq!(e2.prev_hash, done.hash, "chain links to finalized hash");
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_FAILED,
                &ledger_text_hash("boom"),
            )
            .expect("complete 2");

        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, e1.seq);
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        assert_eq!(entries[1].status, TOOL_EFFECT_FAILED);
        assert!(entries[1].result_hash.is_some());

        let report = store.ledger_verify(s.id).expect("verify final");
        assert!(report.chain_ok && report.broken_seq.is_none());
        assert!(report.pending_seqs.is_empty());

        // Limit semantics: 0 = empty, cap keeps chain order.
        assert!(store.ledger_entries(s.id, 0).expect("entries 0").is_empty());
        assert_eq!(store.ledger_entries(s.id, 1).expect("entries 1").len(), 1);
    }

    #[test]
    fn duplicate_begin_is_idempotent_refusal_and_complete_conflicts() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        // Retry regenerating the same deterministic key: existing row
        // returned, nothing written (caller refuses re-execution).
        let (again, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(!created);
        assert_eq!(again.seq, e1.seq);
        assert_eq!(again.hash, e1.hash);
        assert_eq!(
            store.ledger_entries(s.id, 10).expect("entries").len(),
            1,
            "duplicate begin must not append"
        );

        let result = ledger_text_hash("ok-1");
        store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("complete");
        // Identical re-finalization is a no-op; a conflicting one errors.
        let again = store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("idempotent complete");
        assert_eq!(again.status, TOOL_EFFECT_COMPLETED);
        assert!(
            store
                .ledger_complete(&e1.effect_key, TOOL_EFFECT_FAILED, &ledger_text_hash("x"))
                .is_err(),
            "conflicting finalization must error"
        );
        // Unknown key / bad status / bad input are loud errors.
        assert!(
            store
                .ledger_complete("nope:1:0", TOOL_EFFECT_COMPLETED, &result)
                .is_err()
        );
        assert!(
            store
                .ledger_complete(&e1.effect_key, "pending", &result)
                .is_err()
        );
        assert!(
            store
                .ledger_begin(&s.id.to_string(), 1, "", "fs.write", &result)
                .is_err()
        );
    }

    #[test]
    fn tampered_row_breaks_chain_at_its_seq() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
        store
            .ledger_complete(
                &e1.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok"),
            )
            .expect("complete 1");
        let (e2, _) = begin(&store, &s, 2, 0, "fs.edit");
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok2"),
            )
            .expect("complete 2");

        // Naive edit of a stored field (tool name) breaks the hash
        // recomputation at exactly that seq.
        {
            let conn = store.conn.lock().expect("lock");
            conn.execute(
                "UPDATE tool_effects SET tool = 'evil.tool' WHERE seq = ?1",
                params![e1.seq],
            )
            .expect("tamper");
        }
        let report = store.ledger_verify(s.id).expect("verify tampered");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(e1.seq));

        // Status flip pending->completed without hash update also breaks.
        let store2 = SessionStore::in_memory().expect("store2");
        let s2 = ledger_session();
        store2.save(&s2, &[]).expect("save2");
        let (p1, _) = begin(&store2, &s2, 1, 0, "fs.write");
        {
            let conn = store2.conn.lock().expect("lock2");
            conn.execute(
                "UPDATE tool_effects SET status = 'completed', result_hash = 'forged' WHERE seq = ?1",
                params![p1.seq],
            )
            .expect("forge");
        }
        let report = store2.ledger_verify(s2.id).expect("verify forged");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(p1.seq));
        assert!(
            report.pending_seqs.is_empty(),
            "forged row is no longer pending"
        );
    }

    #[test]
    fn verify_unknown_session_is_not_found_and_delete_clears_ledger() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.ledger_verify(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.ledger_entries(uuid::Uuid::new_v4(), 10),
            Err(PrimeCortexError::NotFound(_))
        ));
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
        store.delete(s.id).expect("delete");
        let conn = store.conn.lock().expect("lock");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tool_effects WHERE effect_key = ?1",
                params![e1.effect_key],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(count, 0, "session delete clears its ledger rows");
    }

    #[test]
    fn ledger_survives_reopen_and_chains_continue() {
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = ledger_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
            store
                .ledger_complete(
                    &e1.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok"),
                )
                .expect("complete");
            // Second entry left pending across the reopen (crash sim).
            let (_e2, _) = begin(&store, &s, 1, 1, "git.commit");
        }
        let store = SessionStore::open(&dir).expect("reopen");
        let report = store.ledger_verify(s.id).expect("verify after reopen");
        assert!(report.chain_ok);
        assert_eq!(report.checked, 2);
        assert_eq!(report.pending_seqs.len(), 1);
        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        let _ = std::fs::remove_file(&dir);
    }
}
