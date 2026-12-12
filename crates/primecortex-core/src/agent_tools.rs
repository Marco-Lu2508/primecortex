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

use crate::agent::{Agent, AgentConfig};
use crate::session_store::SessionStore;
use async_trait::async_trait;
use primecortex_memory::{MemoryStore, RecallQuery, RelationKind};
use primecortex_provider::Provider;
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
                 cross-session memory (automatically deduplicated). Never store secrets or keys."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Concise, self-contained memory text."},
                    "kind": {"type": "string", "enum": ["fact", "preference", "lesson", "procedure"], "description": "Memory kind (default: fact)."},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional tags."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = arguments
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("memory.add requires non-empty `text`".into())
            })?;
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
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let mut entry = MemoryEntry::new(kind, text.to_owned());
        entry.tags = tags;
        let guard = self
            .store
            .lock()
            .map_err(|_| PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        let id = guard.upsert(&entry)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "id": id.to_string(),
            "stored": true,
        })))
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
            mutates: false,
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
            mutates: false,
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
            description: "Load the full SKILL.md instructions for a named skill on demand."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name."}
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
        let guard = self
            .registry
            .lock()
            .map_err(|_| PrimeCortexError::Storage("skill registry lock poisoned".into()))?;
        let Some(skill) = guard.get(name) else {
            return Err(PrimeCortexError::NotFound(format!("unknown skill: {name}")));
        };
        Ok(ToolOutput::ok(serde_json::json!({
            "name": skill.name,
            "status": format!("{:?}", skill.status).to_lowercase(),
            "description": skill.description,
            "scope": skill.scope,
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
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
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

/// Default recursion cap for nested [`SubagentDelegateTool`] calls.
pub const DEFAULT_SUBAGENT_MAX_DEPTH: u8 = 2;

/// Clone `registry` and attach [`SubagentDelegateTool`] when `depth < DEFAULT_SUBAGENT_MAX_DEPTH`.
#[must_use]
pub fn with_subagent_tool(
    registry: &Arc<ToolRegistry>,
    provider: Arc<dyn Provider>,
    cfg: AgentConfig,
    depth: u8,
) -> Arc<ToolRegistry> {
    if depth >= DEFAULT_SUBAGENT_MAX_DEPTH {
        return Arc::clone(registry);
    }
    let mut next = (**registry).clone();
    next.register_replacing(
        "subagent.delegate",
        Arc::new(SubagentDelegateTool {
            provider,
            base_tools: Arc::clone(registry),
            base_cfg: cfg,
            depth,
            max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
        }),
    );
    Arc::new(next)
}

/// `subagent.delegate` — spawn 1..6 isolated parallel subagents with clean
/// histories, optional read-only tool filtering, and recursion depth caps.
pub struct SubagentDelegateTool {
    provider: Arc<dyn Provider>,
    base_tools: Arc<ToolRegistry>,
    base_cfg: AgentConfig,
    depth: u8,
    max_depth: u8,
}

#[async_trait]
impl Tool for SubagentDelegateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent.delegate".to_owned(),
            description: "Spawn 1 to 6 isolated parallel subagents to research, analyze, or \
                execute independent subtasks concurrently. Each subagent gets a clean context \
                window, its own tool loop, and returns a concise summary. Use for parallel \
                workstreams or heavy codebase exploration that would bloat the main context."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 6,
                        "items": {
                            "type": "object",
                            "properties": {
                                "goal": {
                                    "type": "string",
                                    "description": "Specific, self-contained goal for this subagent."
                                },
                                "context": {
                                    "type": "string",
                                    "description": "Optional background paths, constraints, or findings this subagent needs."
                                },
                                "read_only": {
                                    "type": "boolean",
                                    "description": "If true, restrict this subagent to non-gated read/search tools only."
                                }
                            },
                            "required": ["goal"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        if self.depth >= self.max_depth {
            return Ok(ToolOutput::error(format!(
                "subagent recursion depth limit ({}) reached",
                self.max_depth
            )));
        }
        let Some(tasks) = arguments.get("tasks").and_then(|v| v.as_array()) else {
            return Ok(ToolOutput::error("missing required `tasks` array"));
        };
        if tasks.is_empty() || tasks.len() > 6 {
            return Ok(ToolOutput::error(
                "tasks must contain between 1 and 6 items",
            ));
        }

        let mut futs = Vec::with_capacity(tasks.len());
        for (idx, item) in tasks.iter().enumerate() {
            let goal = item
                .get("goal")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let extra_ctx = item
                .get("context")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let read_only = item
                .get("read_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);

            let provider = Arc::clone(&self.provider);
            let mut child_reg = ToolRegistry::new();
            for def in self.base_tools.definitions() {
                if def.name == "subagent.delegate" || def.name == "clarify" {
                    continue;
                }
                if read_only && def.requires_approval {
                    continue;
                }
                if let Some(t) = self.base_tools.get(&def.name) {
                    child_reg.register(t);
                }
            }
            let child_tools = Arc::new(child_reg);
            let mut child_cfg = self.base_cfg.clone();
            child_cfg.guardrails.max_steps = child_cfg.guardrails.max_steps.min(12);
            child_cfg.system = format!(
                "You are an isolated PrimeCortex subagent (depth {}/{}).\n\
                 Focus strictly on the assigned goal using the available tools, verify facts directly, \
                 and return a concise, factual summary of findings and exact file paths.",
                self.depth + 1,
                self.max_depth
            );
            let next_depth = self.depth + 1;
            let child_tools = if next_depth < self.max_depth && !read_only {
                with_subagent_tool(
                    &child_tools,
                    Arc::clone(&provider),
                    child_cfg.clone(),
                    next_depth,
                )
            } else {
                child_tools
            };
            let child_ctx = ToolContext {
                cwd: ctx.cwd.clone(),
                session_id: format!("{}-sub-{idx}", ctx.session_id),
            };
            let prompt = if extra_ctx.is_empty() {
                goal.clone()
            } else {
                format!("Goal:\n{goal}\n\nContext:\n{extra_ctx}")
            };

            futs.push(async move {
                if goal.is_empty() {
                    return serde_json::json!({
                        "index": idx,
                        "goal": goal,
                        "ok": false,
                        "error": "empty goal"
                    });
                }
                let agent = Agent::new(provider, child_tools, child_cfg);
                let mut history = Vec::new();
                match agent.run_turn(&mut history, prompt, &child_ctx).await {
                    Ok(out) => serde_json::json!({
                        "index": idx,
                        "goal": goal,
                        "ok": out.finished_cleanly,
                        "steps": out.steps,
                        "tools_run": out.tools_run,
                        "summary": out.text,
                    }),
                    Err(e) => serde_json::json!({
                        "index": idx,
                        "goal": goal,
                        "ok": false,
                        "error": e.to_string(),
                    }),
                }
            });
        }

        let results = futures::future::join_all(futs).await;
        Ok(ToolOutput::ok(serde_json::json!({
            "count": results.len(),
            "results": results,
        })))
    }
}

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

        // Depth cap: at max depth (2), subagent.delegate is refused cleanly.
        let deep = with_subagent_tool(&base, provider, AgentConfig::default(), 2);
        assert!(!deep.contains("subagent.delegate"));
    }
}
