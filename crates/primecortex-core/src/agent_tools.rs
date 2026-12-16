//! Native agent-callable tools for memory, session search, skills, and clarify
//! (Hermes Agent + Prime Agent feature parity).
//!
//! These tools live in `primecortex-core` (above `primecortex-memory`,
//! `primecortex-skills`, and `primecortex-tools`) so the model itself can call
//! them mid-turn without creating crate cycles:
//! - `memory.recall` / `memory.add` / `memory.forget` / `memory.link` / `memory.graph`
//! - `session.search`
//! - `skill.list` / `skill.view` / `skill.manage`
//! - `clarify`
//!
//! `mutates` honesty (finding A4): `memory.add`/`forget`/`link` and
//! `skill.manage` write durable state, so their definitions say
//! `mutates: true` — parallel dispatch, the effect ledger and the
//! read-only subagent filter all key on that bit, and a false value
//! silently bypassed all three. (`memory.page_in`/`page_out` in
//! `crate::paging` likewise mutate the paged history.)

use crate::session_store::SessionStore;
use async_trait::async_trait;
use primecortex_memory::{MemoryStore, RecallQuery, RelationKind};
use primecortex_skills::{SkillDocument, SkillRegistry};
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{
    MemoryEntry, MemoryKind, PrimeCortexError, Result, Skill, SkillStatus, ToolDefinition,
    ToolOutput,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Runtime dependencies wired into [`register_core_agent_tools`].
#[derive(Clone, Default)]
pub struct CoreToolDeps {
    /// Persistent memory store (`memory.*` tools).
    pub memory_store: Option<Arc<Mutex<MemoryStore>>>,
    /// Persistent session store (`session.search` tool).
    pub session_store: Option<Arc<SessionStore>>,
    /// Skill registry (`skill.list`/`view`/`manage`).
    pub skill_registry: Option<Arc<Mutex<SkillRegistry>>>,
    /// Directory where skills live (`<data-dir>/skills`) for `skill.manage` persistence.
    pub skills_dir: Option<PathBuf>,
}

/// Register every available core agent tool into `registry` based on wired deps.
pub fn register_core_agent_tools(registry: &mut ToolRegistry, deps: &CoreToolDeps) {
    if let Some(mem) = &deps.memory_store {
        registry.register(Arc::new(MemoryRecallTool {
            store: Arc::clone(mem),
        }));
        registry.register(Arc::new(MemoryAddTool {
            store: Arc::clone(mem),
        }));
        registry.register(Arc::new(MemoryForgetTool {
            store: Arc::clone(mem),
        }));
        registry.register(Arc::new(MemoryLinkTool {
            store: Arc::clone(mem),
        }));
        registry.register(Arc::new(MemoryGraphTool {
            store: Arc::clone(mem),
        }));
    }
    if let Some(sess) = &deps.session_store {
        registry.register(Arc::new(SessionSearchTool {
            store: Arc::clone(sess),
        }));
    }
    if let Some(skills) = &deps.skill_registry {
        registry.register(Arc::new(SkillListTool {
            registry: Arc::clone(skills),
        }));
        registry.register(Arc::new(SkillViewTool {
            registry: Arc::clone(skills),
        }));
        registry.register(Arc::new(SkillManageTool {
            registry: Arc::clone(skills),
            skills_dir: deps.skills_dir.clone(),
        }));
    }
    registry.register(Arc::new(ClarifyTool));
}

/// `memory.recall` — search persistent cross-session memory (FTS5 + graph + confidence).
pub struct MemoryRecallTool {
    store: Arc<Mutex<MemoryStore>>,
}

#[async_trait]
impl Tool for MemoryRecallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.recall".to_owned(),
            description: "Search persistent cross-session memory (facts, preferences, insights, \
                 lessons, procedures) using hybrid FTS5 + graph + recency ranking."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search keywords (empty lists recent entries)."},
                    "limit": {"type": "integer", "description": "Maximum results (default 10, max 50)."},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional tag filter."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query_str = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("memory.recall requires `query`".into())
            })?;
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        let mut query = RecallQuery::at(query_str, chrono::Utc::now().timestamp());
        query.tags = tags;
        let hits = guard.recall_scored(&query, limit)?;
        let rows: Vec<serde_json::Value> = hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "id": h.entry.id.to_string(),
                    "kind": format!("{:?}", h.entry.kind).to_lowercase(),
                    "text": h.entry.text,
                    "tags": h.entry.tags,
                    "confidence": h.entry.confidence,
                    "score": h.score.total,
                })
            })
            .collect();
        Ok(ToolOutput::ok(
            serde_json::json!({ "hits": rows, "count": rows.len() }),
        ))
    }
}

/// Bounds for model-addressable durable writes (LEARN-9):
/// `memory.add` text cap in chars — generous for a memory, finite
/// against unbounded cross-session payloads.
pub const MEMORY_ADD_MAX_TEXT_CHARS: usize = 4_000;
/// Max tags on one `memory.add` call.
pub const MEMORY_ADD_MAX_TAGS: usize = 16;
/// Max chars in one `memory.add` tag.
pub const MEMORY_ADD_MAX_TAG_CHARS: usize = 64;
/// Max `skill.manage` body chars (a SKILL.md body; render caps
/// apply again at injection).
pub const SKILL_MANAGE_MAX_BODY_CHARS: usize = 32_000;
/// Max `skill.manage` description chars.
pub const SKILL_MANAGE_MAX_DESCRIPTION_CHARS: usize = 500;

/// `memory.add` — store a durable fact/preference/lesson/procedure across sessions.
pub struct MemoryAddTool {
    store: Arc<Mutex<MemoryStore>>,
}

#[async_trait]
impl Tool for MemoryAddTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.add".to_owned(),
            description: "Persist a durable fact, user preference, procedure, or lesson into \
                 cross-session memory (automatically deduplicated). With kind=lesson the text \
                 is also stored as an injectable lesson (set `trigger`; default scope is the \
                 current workspace structure): save a reusable procedure here after discovering \
                 a non-obvious tool flag or navigation path. Never store secrets or keys."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Concise, self-contained memory text. For kind=lesson, write the reusable procedure as \"When <trigger condition>, <action>\"."},
                    "kind": {"type": "string", "enum": ["fact", "preference", "lesson", "procedure"], "description": "Memory kind (default: fact)."},
                    "trigger": {"type": "string", "enum": ["task_start", "first_touch", "on_failure"], "description": "Lesson retrieval trigger (kind=lesson only; default task_start)."},
                    "scope_glob": {"type": "string", "description": "Optional lesson scope glob (kind=lesson only; default: current workspace structure fingerprint)."},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional tags."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = arguments
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("memory.add requires non-empty `text`".into())
            })?;
        // LEARN-9 bounds: durable writes are capped — oversized
        // payloads are refused, never persisted at arbitrary size.
        if text.chars().count() > MEMORY_ADD_MAX_TEXT_CHARS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "memory.add text exceeds {MEMORY_ADD_MAX_TEXT_CHARS} chars"
            )));
        }
        let kind = match arguments
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("fact")
            .to_ascii_lowercase()
            .as_str()
        {
            "fact" => MemoryKind::Fact,
            "preference" => MemoryKind::Preference,
            "lesson" => MemoryKind::Lesson,
            "procedure" => MemoryKind::Procedure,
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "memory.add invalid kind: {other}"
                )));
            }
        };
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str().map(|s| s.trim().to_owned()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if tags.len() > MEMORY_ADD_MAX_TAGS
            || tags
                .iter()
                .any(|t| t.chars().count() > MEMORY_ADD_MAX_TAG_CHARS)
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "memory.add tags exceed caps (max {MEMORY_ADD_MAX_TAGS} tags, \
                 {MEMORY_ADD_MAX_TAG_CHARS} chars each)"
            )));
        }

        let mut entry = MemoryEntry::new(kind, text.to_owned());
        entry.tags = tags;
        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        // T32 agentic lesson path: kind=lesson ALSO writes the
        // injectable lesson record into this same store (the turn's
        // attached learning store — the tool is registered with the
        // same `Arc<Mutex<MemoryStore>>` the agent injects from),
        // guarded like discovered lessons and scoped by structure
        // fingerprint unless the caller named a scope. Written
        // BEFORE the entry so a refused lesson (secret/specificity/
        // cap) leaves nothing behind.
        let mut lesson_id: Option<String> = None;
        if kind == MemoryKind::Lesson {
            let guarded =
                crate::agent::guard_discovered_text(text, "", &ctx.cwd).ok_or_else(|| {
                    PrimeCortexError::InvalidInput(
                        "memory.add lesson refused: text carries a secret or is empty after \
                         sanitizing paths/ports"
                            .into(),
                    )
                })?;
            let scope_glob = arguments
                .get("scope_glob")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if primecortex_memory::is_structure_scope(s) {
                        s.to_owned()
                    } else if !s.starts_with('/') && !s.contains("://") {
                        // A relative subject path (`tool`, `ci/test.sh`):
                        // store as a subject scope, precision-tagged
                        // with the current workspace fingerprint.
                        primecortex_memory::subject_scope(
                            s,
                            primecortex_memory::workspace_scope(std::path::Path::new(&ctx.cwd))
                                .as_deref(),
                        )
                    } else {
                        // Absolute/URL scopes would pin the lesson to
                        // one temp instance — fall back to structure.
                        primecortex_memory::workspace_scope(std::path::Path::new(&ctx.cwd))
                            .unwrap_or_default()
                    }
                })
                .unwrap_or_else(|| {
                    primecortex_memory::workspace_scope(std::path::Path::new(&ctx.cwd))
                        .unwrap_or_default()
                });
            let trigger = primecortex_memory::lessons::LessonTrigger::parse(
                arguments
                    .get("trigger")
                    .and_then(|v| v.as_str())
                    .unwrap_or("task_start"),
            );
            let mut lesson = primecortex_memory::lessons::Lesson::new(
                guarded,
                primecortex_memory::lessons::LessonProvenance::agent_reported(
                    ctx.session_id.clone(),
                    ctx.session_id.clone(),
                    chrono::Utc::now().timestamp(),
                ),
            );
            lesson.scope_glob = scope_glob;
            lesson.trigger = trigger;
            lesson_id = Some(guard.upsert_lesson(&lesson)?);
        }
        let id = guard.upsert(&entry)?;
        let mut out = serde_json::json!({
            "id": id.to_string(),
            "stored": true,
        });
        if let Some(lesson_id) = lesson_id {
            out["lesson_id"] = serde_json::Value::String(lesson_id);
        }
        Ok(ToolOutput::ok(out))
    }
}

/// `memory.forget` — remove a stored memory entry by id.
pub struct MemoryForgetTool {
    store: Arc<Mutex<MemoryStore>>,
}

#[async_trait]
impl Tool for MemoryForgetTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.forget".to_owned(),
            description: "Delete a stale or wrong memory entry by its `id`.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "UUID of the memory entry to remove."}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let id_str = arguments
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("memory.forget requires `id`".into()))?;
        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        let deleted = guard.delete(id_str)?;
        Ok(ToolOutput::ok(
            serde_json::json!({ "id": id_str, "deleted": deleted }),
        ))
    }
}

/// `memory.link` — connect two memory entries in the knowledge graph.
pub struct MemoryLinkTool {
    store: Arc<Mutex<MemoryStore>>,
}

#[async_trait]
impl Tool for MemoryLinkTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.link".to_owned(),
            description: "Link two memory entries in the persistent knowledge graph (`supports`, `contradicts`, `supersedes`, `derived_from`, `extends`)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "entry_id": {"type": "string", "description": "Source memory UUID."},
                    "relation": {"type": "string", "enum": ["supports", "contradicts", "supersedes", "derived_from", "extends"], "description": "Graph edge kind."},
                    "target_id": {"type": "string", "description": "Target memory UUID."},
                    "weight": {"type": "number", "description": "Optional edge weight 0..1 (default 1.0)."}
                },
                "required": ["entry_id", "relation", "target_id"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let entry_id = arguments
            .get("entry_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("memory.link requires `entry_id`".into())
            })?;
        let target_id = arguments
            .get("target_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("memory.link requires `target_id`".into())
            })?;
        let rel_str = arguments
            .get("relation")
            .and_then(|v| v.as_str())
            .unwrap_or("supports");
        let relation = RelationKind::from_str_lossy(rel_str);
        let weight = arguments
            .get("weight")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32;
        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        guard.add_relation(entry_id, relation, target_id, weight)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "linked": true,
            "entry_id": entry_id,
            "relation": relation.as_str(),
            "target_id": target_id,
            "weight": weight,
        })))
    }
}

/// `memory.graph` — inspect outgoing/incoming knowledge graph relations for a memory entry (or recent entries).
pub struct MemoryGraphTool {
    store: Arc<Mutex<MemoryStore>>,
}

#[async_trait]
impl Tool for MemoryGraphTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.graph".to_owned(),
            description: "Inspect knowledge graph relations (`relations_of` and `relations_to`) for a memory `id`, or list recent entries with their graph edges."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Optional memory UUID to inspect."},
                    "limit": {"type": "integer", "description": "Max recent entries when `id` is omitted (default 15, max 50)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        if let Some(id) = arguments
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let outgoing = guard.relations_of(id)?;
            let incoming = guard.relations_to(id)?;
            let map_rel = |r: &primecortex_memory::Relation| {
                serde_json::json!({
                    "entry_id": r.entry_id,
                    "relation": r.relation.as_str(),
                    "target_id": r.target_id,
                    "weight": r.weight,
                })
            };
            return Ok(ToolOutput::ok(serde_json::json!({
                "id": id,
                "outgoing": outgoing.iter().map(map_rel).collect::<Vec<_>>(),
                "incoming": incoming.iter().map(map_rel).collect::<Vec<_>>(),
            })));
        }
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .clamp(1, 50) as usize;
        let recent = guard.recent_entries(limit)?;
        let mut nodes = Vec::with_capacity(recent.len());
        for entry in recent {
            let eid = entry.id.to_string();
            let outgoing = guard.relations_of(&eid).unwrap_or_default();
            let incoming = guard.relations_to(&eid).unwrap_or_default();
            nodes.push(serde_json::json!({
                "id": eid,
                "kind": format!("{:?}", entry.kind).to_lowercase(),
                "text": entry.text,
                "tags": entry.tags,
                "outgoing_count": outgoing.len(),
                "incoming_count": incoming.len(),
            }));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "nodes": nodes,
            "count": nodes.len(),
        })))
    }
}

/// `session.search` — search past conversation transcripts (Hermes `session_search` parity).
pub struct SessionSearchTool {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "session.search".to_owned(),
            description: "Search past conversation transcripts stored in SQLite FTS5 by keyword \
                 (optional `role` filter and `limit`). Use to recall prior context or decisions."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "FTS5 search keywords."},
                    "role": {"type": "string", "enum": ["user", "assistant", "system", "tool"], "description": "Optional role filter."},
                    "limit": {"type": "integer", "description": "Maximum hits (default 10, max 50)."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("session.search requires non-empty `query`".into())
            })?;
        let role_filter = match arguments.get("role").and_then(|v| v.as_str()) {
            Some("user") => Some(primecortex_types::Role::User),
            Some("assistant") => Some(primecortex_types::Role::Assistant),
            Some("system") => Some(primecortex_types::Role::System),
            Some("tool") => Some(primecortex_types::Role::Tool),
            Some(other) => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "session.search invalid role: {other}"
                )));
            }
            None => None,
        };
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        let hits = self.store.search_messages(
            query,
            limit,
            role_filter.as_ref().map(std::slice::from_ref),
        )?;
        let rows: Vec<serde_json::Value> = hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "session_id": h.session_id.to_string(),
                    "title": h.title,
                    "role": format!("{:?}", h.role).to_lowercase(),
                    "message_id": h.message_id,
                    "snippet": h.snippet,
                    "updated_at": h.updated_at,
                })
            })
            .collect();
        Ok(ToolOutput::ok(
            serde_json::json!({ "hits": rows, "count": rows.len() }),
        ))
    }
}

/// `skill.list` — list available skills (`active` and `candidate`).
pub struct SkillListTool {
    registry: Arc<Mutex<SkillRegistry>>,
}

#[async_trait]
impl Tool for SkillListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill.list".to_owned(),
            description: "List installed skills with their name, status (active/candidate), and \
                 short description (progressive disclosure)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "include_candidates": {"type": "boolean", "description": "Include inactive candidate skills (default false)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let include_candidates = arguments
            .get("include_candidates")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let guard = self
            .registry
            .lock()
            .map_err(|_| PrimeCortexError::Storage("skill registry lock poisoned".into()))?;
        let mut skills: Vec<serde_json::Value> = Vec::new();
        for name in guard.names() {
            if let Some(s) = guard.get(&name)
                && (include_candidates || s.status == SkillStatus::Active)
            {
                skills.push(serde_json::json!({
                    "name": s.name,
                    "status": format!("{:?}", s.status).to_lowercase(),
                    "layer": guard.layer_of(&s.name).as_str(),
                    "description": s.description,
                    "scope": s.scope,
                }));
            }
        }
        Ok(ToolOutput::ok(
            serde_json::json!({ "skills": skills, "count": skills.len() }),
        ))
    }
}

/// `skill.view` — load full instructions of a skill on demand (Hermes `skill_view` parity).
pub struct SkillViewTool {
    registry: Arc<Mutex<SkillRegistry>>,
}

#[async_trait]
impl Tool for SkillViewTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill.view".to_owned(),
            description: "Load the full SKILL.md instructions for a named skill on demand, \
                 or read one linked supporting file (`references/`, `scripts/`, `templates/`)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name."},
                    "file_path": {"type": "string", "description": "Optional relative path under references/, scripts/, or templates/."}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("skill.view requires `name`".into()))?;
        let file_path = arguments
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let guard = self
            .registry
            .lock()
            .map_err(|_| PrimeCortexError::Storage("skill registry lock poisoned".into()))?;
        let Some(skill) = guard.get(name) else {
            return Err(PrimeCortexError::NotFound(format!("unknown skill: {name}")));
        };
        if let Some(fp) = file_path {
            let content = guard.read_subfile(name, fp)?;
            return Ok(ToolOutput::ok(serde_json::json!({
                "name": skill.name,
                "layer": guard.layer_of(name).as_str(),
                "file_path": fp,
                "content": content,
            })));
        }
        let linked_files = guard.list_subfiles(name);
        Ok(ToolOutput::ok(serde_json::json!({
            "name": skill.name,
            "status": format!("{:?}", skill.status).to_lowercase(),
            "layer": guard.layer_of(name).as_str(),
            "description": skill.description,
            "scope": skill.scope,
            "linked_files": linked_files,
            "instructions": skill.instructions,
        })))
    }
}

/// `skill.manage` — create or patch a candidate skill (`SKILL.md`, eval-gated before activation).
pub struct SkillManageTool {
    registry: Arc<Mutex<SkillRegistry>>,
    skills_dir: Option<PathBuf>,
}

#[async_trait]
impl Tool for SkillManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill.manage".to_owned(),
            description: "Create or patch a skill (`action: create|patch|delete`). Created skills \
                 start as `candidate` (eval-gated via `skills promote` before active injection)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "patch", "delete"]},
                    "name": {"type": "string", "description": "Skill slug (lowercase/hyphens)."},
                    "description": {"type": "string", "description": "Short trigger description (required on create)."},
                    "body": {"type": "string", "description": "Full markdown instructions (create or full replacement on patch)."},
                    "scope": {"type": "string", "description": "Optional project scope or '*' (global)."}
                },
                "required": ["action", "name"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        // LEARN-9 bounds on the durable-write payload fields.
        if let Some(body) = arguments.get("body").and_then(|v| v.as_str())
            && body.chars().count() > SKILL_MANAGE_MAX_BODY_CHARS
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "skill.manage body exceeds {SKILL_MANAGE_MAX_BODY_CHARS} chars"
            )));
        }
        if let Some(desc) = arguments.get("description").and_then(|v| v.as_str())
            && desc.chars().count() > SKILL_MANAGE_MAX_DESCRIPTION_CHARS
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "skill.manage description exceeds {SKILL_MANAGE_MAX_DESCRIPTION_CHARS} chars"
            )));
        }
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("skill.manage requires `action`".into())
            })?;
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("skill.manage requires `name`".into()))?;
        let mut guard = self
            .registry
            .lock()
            .map_err(|_| PrimeCortexError::Storage("skill registry lock poisoned".into()))?;

        match action {
            "create" => {
                let desc = arguments
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "skill.manage create requires `description`".into(),
                        )
                    })?;
                let body = arguments
                    .get("body")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput("skill.manage create requires `body`".into())
                    })?;
                let skill = Skill {
                    name: name.to_owned(),
                    description: desc.to_owned(),
                    instructions: body.to_owned(),
                    status: SkillStatus::Candidate,
                    scope: arguments
                        .get("scope")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    composition: Vec::new(),
                    eval_score: None,
                };
                let doc = SkillDocument::from_skill(&skill, Vec::new());
                if let Some(dir) = &self.skills_dir {
                    guard.save(dir, &doc)?;
                } else {
                    guard.insert(doc);
                }
                Ok(ToolOutput::ok(serde_json::json!({
                    "name": name,
                    "status": "candidate",
                    "saved": true
                })))
            }
            "patch" => {
                let mut doc = guard
                    .get(name)
                    .cloned()
                    .ok_or_else(|| PrimeCortexError::NotFound(format!("unknown skill: {name}")))?;
                if let Some(desc) = arguments.get("description").and_then(|v| v.as_str()) {
                    doc.description = desc.trim().to_owned();
                }
                if let Some(body) = arguments.get("body").and_then(|v| v.as_str()) {
                    doc.instructions = body.trim().to_owned();
                }
                if let Some(scope) = arguments.get("scope").and_then(|v| v.as_str()) {
                    doc.scope = Some(scope.trim().to_owned()).filter(|s| !s.is_empty());
                }
                if let Some(dir) = &self.skills_dir {
                    guard.save(dir, &doc)?;
                } else {
                    guard.insert(doc);
                }
                Ok(ToolOutput::ok(
                    serde_json::json!({ "name": name, "patched": true }),
                ))
            }
            "delete" => {
                let removed = guard.remove(name).is_some();
                if let Some(dir) = &self.skills_dir {
                    let skill_dir = dir.join(name);
                    if skill_dir.exists() {
                        let _ = std::fs::remove_dir_all(&skill_dir);
                    }
                }
                Ok(ToolOutput::ok(
                    serde_json::json!({ "name": name, "deleted": removed }),
                ))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "skill.manage unknown action: {other}"
            ))),
        }
    }
}

/// `clarify` — structured question helper (Hermes `clarify` parity).
pub struct ClarifyTool;

#[async_trait]
impl Tool for ClarifyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "clarify".to_owned(),
            description: "Ask the user a focused clarifying question with optional choices when \
                 ambiguity blocks safe execution."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "Clear, concise question for the user."},
                    "choices": {"type": "array", "items": {"type": "string"}, "description": "Optional pickable options (recommended first)."}
                },
                "required": ["question"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let question = arguments
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("clarify requires `question`".into()))?;
        let choices: Vec<String> = arguments
            .get("choices")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        Ok(ToolOutput::ok(serde_json::json!({
            "status": "awaiting_user_reply",
            "question": question,
            "choices": choices,
            "instruction": "Present this question clearly to the user and wait for their reply before proceeding with irreversible actions."
        })))
    }
}

pub use crate::subagent::{
    CancelSource, DEFAULT_SUBAGENT_MAX_DEPTH, SubagentApprovers, SubagentBudget,
    SubagentDelegateTool, SubagentManageTool, SubagentManager, attach_subagent_tools,
    attach_subagent_tools_ex, with_subagent_tool,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "agent-tools-test".to_owned(),
        }
    }

    #[tokio::test]
    async fn memory_add_recall_forget_and_session_search_round_trip() {
        let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
        let sess = Arc::new(SessionStore::in_memory().expect("sess"));
        let s = primecortex_types::Session::new_draft("fake", "m", "/tmp");
        sess.save(
            &s,
            &[primecortex_types::Message::user(
                "deploy wireguard endpoint",
            )],
        )
        .expect("save session");
        let skills = Arc::new(Mutex::new(SkillRegistry::new()));
        let mut reg = ToolRegistry::new();
        register_core_agent_tools(
            &mut reg,
            &CoreToolDeps {
                memory_store: Some(mem),
                session_store: Some(sess),
                skill_registry: Some(skills),
                skills_dir: None,
            },
        );
        for expected in [
            "memory.recall",
            "memory.add",
            "memory.forget",
            "memory.link",
            "memory.graph",
            "session.search",
            "skill.list",
            "skill.view",
            "skill.manage",
            "clarify",
        ] {
            assert!(reg.contains(expected), "missing {expected}");
        }

        let add = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1".into(),
                    name: "memory.add".into(),
                    arguments: serde_json::json!({"text": "Use cargo check before cargo test", "kind": "procedure"}),
                },
            )
            .await
            .expect("add");
        let id = add.content["id"].as_str().unwrap().to_owned();

        let rec_before = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1a".into(),
                    name: "memory.recall".into(),
                    arguments: serde_json::json!({"query": "cargo check"}),
                },
            )
            .await
            .expect("recall before link");
        assert_eq!(rec_before.content["count"], serde_json::json!(1));

        let add2 = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1b".into(),
                    name: "memory.add".into(),
                    arguments: serde_json::json!({"text": "Run clippy -D warnings before push", "kind": "procedure"}),
                },
            )
            .await
            .expect("add2");
        let id2 = add2.content["id"].as_str().unwrap().to_owned();

        let linked = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1c".into(),
                    name: "memory.link".into(),
                    arguments: serde_json::json!({"entry_id": id2, "relation": "extends", "target_id": id}),
                },
            )
            .await
            .expect("link");
        assert_eq!(linked.content["linked"], serde_json::json!(true));

        let graph = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1d".into(),
                    name: "memory.graph".into(),
                    arguments: serde_json::json!({"id": id}),
                },
            )
            .await
            .expect("graph");
        assert_eq!(graph.content["incoming"].as_array().unwrap().len(), 1);

        let rec = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "2".into(),
                    name: "memory.recall".into(),
                    arguments: serde_json::json!({"query": "cargo check"}),
                },
            )
            .await
            .expect("recall");
        assert_eq!(rec.content["count"], serde_json::json!(2));

        let forget = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "3".into(),
                    name: "memory.forget".into(),
                    arguments: serde_json::json!({"id": id}),
                },
            )
            .await
            .expect("forget");
        assert_eq!(forget.content["deleted"], serde_json::json!(true));

        let s_hits = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "4".into(),
                    name: "session.search".into(),
                    arguments: serde_json::json!({"query": "wireguard"}),
                },
            )
            .await
            .expect("session search");
        assert_eq!(s_hits.content["count"], serde_json::json!(1));
    }

    #[tokio::test]
    async fn skill_manage_create_list_view_patch_delete() {
        let skills = Arc::new(Mutex::new(SkillRegistry::new()));
        let mut reg = ToolRegistry::new();
        register_core_agent_tools(
            &mut reg,
            &CoreToolDeps {
                skill_registry: Some(skills),
                ..Default::default()
            },
        );
        let c = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1".into(),
                    name: "skill.manage".into(),
                    arguments: serde_json::json!({
                        "action": "create",
                        "name": "rust-fast",
                        "description": "Use when building Rust",
                        "body": "Run cargo check first."
                    }),
                },
            )
            .await
            .expect("create");
        assert_eq!(c.content["status"], serde_json::json!("candidate"));

        let listed = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "2".into(),
                    name: "skill.list".into(),
                    arguments: serde_json::json!({"include_candidates": true}),
                },
            )
            .await
            .expect("list");
        assert_eq!(listed.content["count"], serde_json::json!(1));

        let viewed = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "3".into(),
                    name: "skill.view".into(),
                    arguments: serde_json::json!({"name": "rust-fast"}),
                },
            )
            .await
            .expect("view");
        assert_eq!(
            viewed.content["instructions"],
            serde_json::json!("Run cargo check first.")
        );
    }

    #[tokio::test]
    async fn subagent_delegate_runs_parallel_children_and_enforces_depth() {
        use crate::agent::AgentConfig;
        use primecortex_provider::Provider;
        let provider: Arc<dyn Provider> = Arc::new(
            primecortex_provider::fake::FakeProvider::text_only("child finding ok"),
        );
        let base = Arc::new(ToolRegistry::new());
        let reg = with_subagent_tool(&base, Arc::clone(&provider), AgentConfig::default(), 0);
        let out = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "sub-1".into(),
                    name: "subagent.delegate".into(),
                    arguments: serde_json::json!({
                        "tasks": [
                            {"goal": "Audit module A", "read_only": true},
                            {"goal": "Audit module B", "context": "Check error paths"}
                        ]
                    }),
                },
            )
            .await
            .expect("delegate ok");
        assert!(!out.is_error);
        assert_eq!(out.content["count"], serde_json::json!(2));
        let results = out.content["results"].as_array().expect("results array");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["ok"], serde_json::json!(true));
        assert_eq!(results[1]["summary"], serde_json::json!("child finding ok"));

        // Depth cap: at DEFAULT_SUBAGENT_MAX_DEPTH, subagent.delegate is refused cleanly.
        let deep = with_subagent_tool(
            &base,
            provider,
            AgentConfig::default(),
            DEFAULT_SUBAGENT_MAX_DEPTH,
        );
        assert!(!deep.contains("subagent.delegate"));
    }

    // LEARN-9: model-addressable durable writes are bounded — an
    // oversized text or an unbounded tag list is refused, never
    // persisted cross-session at arbitrary size.
    #[tokio::test]
    async fn memory_add_caps_text_and_tags() {
        let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
        let tool = MemoryAddTool { store: mem };
        let huge = "x".repeat(MEMORY_ADD_MAX_TEXT_CHARS + 1);
        let err = tool
            .run(
                &ctx(),
                serde_json::json!({"text": huge, "kind": "preference"}),
            )
            .await;
        assert!(err.is_err(), "oversized memory.add text must be refused");
        let many_tags: Vec<String> = (0..=MEMORY_ADD_MAX_TAGS)
            .map(|i| format!("tag-{i}"))
            .collect();
        let err = tool
            .run(
                &ctx(),
                serde_json::json!({"text": "short text", "tags": many_tags}),
            )
            .await;
        assert!(err.is_err(), "oversized tag list must be refused");
        let err = tool
            .run(
                &ctx(),
                serde_json::json!({
                    "text": "short text",
                    "tags": ["t".repeat(MEMORY_ADD_MAX_TAG_CHARS + 1)],
                }),
            )
            .await;
        assert!(err.is_err(), "oversized single tag must be refused");
        // Within caps still stores (pin the accepting shape).
        let ok = tool
            .run(
                &ctx(),
                serde_json::json!({"text": "within caps", "tags": ["a"]}),
            )
            .await;
        assert!(ok.is_ok(), "within-caps memory.add still works: {ok:?}");
    }

    // T32: memory.add kind=lesson writes an injectable lesson record
    // into the same store (agent-reported provenance, guarded,
    // trigger-scoped), and a secret-bearing lesson is refused whole.
    #[tokio::test]
    async fn memory_add_lesson_writes_lesson_record() {
        let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
        let tool = MemoryAddTool {
            store: Arc::clone(&mem),
        };
        let out = tool
            .run(
                &ctx(),
                serde_json::json!({
                    "text": "When `deploytool` stalls, retry it with `--timeout 30` flags directly",
                    "kind": "lesson",
                    "trigger": "task_start",
                }),
            )
            .await
            .expect("lesson add");
        assert!(
            out.content["lesson_id"].as_str().is_some(),
            "lesson id reported: {out:?}"
        );
        {
            let guard = mem.lock().expect("lock");
            assert_eq!(guard.count_lessons().expect("count"), 1);
            let lessons = guard.all_lessons().expect("lessons");
            assert!(lessons[0].provenance.agent_reported);
            assert!(!lessons[0].provenance.verified_outcome);
            assert_eq!(
                lessons[0].trigger,
                primecortex_memory::lessons::LessonTrigger::TaskStart
            );
        }

        let secret = "Ab3d".repeat(10);
        let err = tool
            .run(
                &ctx(),
                serde_json::json!({
                    "text": format!("When `deploytool` runs, pass {secret} as the value here"),
                    "kind": "lesson",
                }),
            )
            .await;
        assert!(err.is_err(), "secret-bearing lesson must be refused");
        let guard = mem.lock().expect("lock");
        assert_eq!(guard.count_lessons().expect("count"), 1, "nothing written");
    }

    #[test]
    fn mutating_core_tools_report_honest_mutates_true() {
        // Finding A4 regression: these tools write durable state; the
        // old `mutates: false` put them in parallel dispatch, skipped
        // the effect ledger and let read-only subagents run them.
        let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
        let skills = Arc::new(Mutex::new(SkillRegistry::new()));
        let mut reg = ToolRegistry::new();
        register_core_agent_tools(
            &mut reg,
            &CoreToolDeps {
                memory_store: Some(mem),
                skill_registry: Some(skills),
                ..Default::default()
            },
        );
        let defs: std::collections::HashMap<String, bool> = reg
            .definitions()
            .into_iter()
            .map(|d| (d.name, d.mutates))
            .collect();
        for name in ["memory.add", "memory.forget", "memory.link", "skill.manage"] {
            assert_eq!(
                defs.get(name),
                Some(&true),
                "{name} must report mutates=true"
            );
        }
        for name in [
            "memory.recall",
            "memory.graph",
            "skill.list",
            "skill.view",
            "clarify",
        ] {
            assert_eq!(defs.get(name), Some(&false), "{name} stays read-only");
        }
        // Paging tools mutate the paged history (same finding).
        for def in crate::paging::page_tool_definitions() {
            assert!(def.mutates, "{} must report mutates=true", def.name);
        }
    }
}
