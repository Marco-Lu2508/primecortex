//! Agent-facing tools backed by the pure-Rust vault database & VCS:
//! - `vault.note`: self-documenting Markdown note writer (infra, projects, runbooks, memory)
//! - `vault.search`: pure-Rust BM25 + 1-hop Knowledge Graph recall
//! - `vault.history`: pure-Rust commit log, diff & rollback
//! - `vault.sync`: pull/push shared memory & skills across multi-container Git remotes

use crate::{RustVaultDb, VaultVcs};
use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Shared handle to one vault directory (pure-Rust DB + pure-Rust VCS).
#[derive(Clone)]
pub struct SharedVault {
    root: PathBuf,
    author: String,
    db: Arc<Mutex<RustVaultDb>>,
    vcs: VaultVcs,
}

impl SharedVault {
    /// Open or initialize a shared vault at `root`.
    pub fn open(root: PathBuf, author: impl Into<String>) -> Result<Self> {
        std::fs::create_dir_all(&root)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir vault: {e}")))?;
        let db = RustVaultDb::open(&root)?;
        let vcs = VaultVcs::open(&root)?;
        Ok(Self {
            root,
            author: author.into(),
            db: Arc::new(Mutex::new(db)),
            vcs,
        })
    }

    /// Root path of this vault.
    #[must_use]
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Write a note into the embedded Pure-Rust BM25/Graph DB and record a VCS commit.
    pub fn put_and_commit(
        &self,
        path: &str,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        commit_msg: &str,
    ) -> Result<()> {
        if let Ok(mut db) = self.db.lock() {
            db.put_note(path, title, topic, body, tags, &self.author)?;
        }
        let _ = self.vcs.commit(&self.author, commit_msg);
        Ok(())
    }

    /// Search the embedded Pure-Rust BM25 + 1-hop Knowledge Graph DB.
    #[must_use]
    pub fn search(&self, query: &str, topic: Option<&str>, limit: usize) -> Vec<crate::SearchHit> {
        self.db
            .lock()
            .map(|db| db.search(query, topic, limit))
            .unwrap_or_default()
    }

    /// Register `vault.note`, `vault.search`, `vault.link`, `vault.graph`, `vault.history`, and `vault.sync` into `registry`.
    pub fn register_tools(&self, registry: &mut ToolRegistry) {
        registry.register(Arc::new(VaultNoteTool {
            vault: self.clone(),
        }));
        registry.register(Arc::new(VaultSearchTool {
            vault: self.clone(),
        }));
        registry.register(Arc::new(VaultLinkTool {
            vault: self.clone(),
        }));
        registry.register(Arc::new(VaultGraphTool {
            vault: self.clone(),
        }));
        registry.register(Arc::new(VaultHistoryTool {
            vault: self.clone(),
        }));
        registry.register(Arc::new(VaultSyncTool {
            vault: self.clone(),
        }));
    }
}

/// `vault.note` — write/update durable Markdown knowledge (infrastructure, hosts, runbooks, conventions)
/// with automatic pure-Rust DB indexing, optional Knowledge Graph edges, and VCS commit.
pub struct VaultNoteTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultNoteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.note".to_owned(),
            description: "Write or update a durable, versioned Markdown note in the shared \
                pure-Rust knowledge vault (e.g. `notes/infra/servers.md`, `MEMORY.md`, \
                `USER.md`, `notes/projects/app.md`), optionally recording Knowledge Graph \
                edges (`from`, `relation`, `to`). Automatically commits a pure-Rust snapshot."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string", "description": "Relative Markdown path (e.g. `notes/infra/homelab.md`)."},
                    "title": {"type": "string", "description": "Short human-readable title."},
                    "category": {"type": "string", "description": "Category (`infra`, `memory`, `user`, `project`, `runbook`, `skill`)."},
                    "body": {"type": "string", "description": "Markdown content to store."},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "edges": {
                        "type": "array",
                        "description": "Optional 1-hop Knowledge Graph edges [{from, relation, to}].",
                        "items": {
                            "type": "object",
                            "properties": {
                                "from": {"type": "string"},
                                "relation": {"type": "string"},
                                "to": {"type": "string"}
                            },
                            "required": ["from", "relation", "to"]
                        }
                    },
                    "message": {"type": "string", "description": "Optional commit message."}
                },
                "required": ["key", "body"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = arguments
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("vault.note: key required".into()))?;
        let body = arguments
            .get("body")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("vault.note: body required".into()))?;
        let title = arguments
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let category = arguments
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("note");
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let msg = arguments
            .get("message")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("update {key}"));

        let doc = {
            let mut db = self
                .vault
                .db
                .lock()
                .map_err(|_| PrimeCortexError::Storage("vault db lock poisoned".into()))?;
            let doc = db.put_note(key, title, category, body, tags, &self.vault.author)?;
            if let Some(edges) = arguments.get("edges").and_then(|v| v.as_array()) {
                for e in edges {
                    if let (Some(f), Some(r), Some(t)) = (
                        e.get("from").and_then(|v| v.as_str()),
                        e.get("relation").and_then(|v| v.as_str()),
                        e.get("to").and_then(|v| v.as_str()),
                    ) {
                        let _ = db.add_edge(f, r, t);
                    }
                }
            }
            doc
        };
        let commit = self.vault.vcs.commit(&self.vault.author, &msg)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "saved": true,
            "key": doc.key,
            "sha256": doc.content_sha256,
            "commit": commit.sha,
        })))
    }
}

/// `vault.search` — BM25 full-text + 1-hop Knowledge Graph search over the shared pure-Rust vault.
pub struct VaultSearchTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.search".to_owned(),
            description: "Search durable infrastructure notes, memory, runbooks, and skills \
                in the pure-Rust vault using BM25 ranking + 1-hop Knowledge Graph relations."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "category": {"type": "string"},
                    "limit": {"type": "integer"}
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
            .unwrap_or("");
        let category = arguments.get("category").and_then(|v| v.as_str());
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(8)
            .clamp(1, 50) as usize;
        let hits = {
            let mut db = self
                .vault
                .db
                .lock()
                .map_err(|_| PrimeCortexError::Storage("vault db lock poisoned".into()))?;
            let _ = db.index_workspace_markdown();
            db.search(query, category, limit)
        };
        Ok(ToolOutput::ok(serde_json::json!({
            "count": hits.len(),
            "hits": hits,
        })))
    }
}

/// `vault.history` — inspect pure-Rust commit history or roll back to an earlier commit SHA.
pub struct VaultHistoryTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultHistoryTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.history".to_owned(),
            description: "Inspect pure-Rust commit history of the shared memory & skills vault \
                or restore an earlier snapshot by SHA."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["log", "rollback"]},
                    "limit": {"type": "integer"},
                    "sha": {"type": "string", "description": "Target commit SHA for action=rollback."}
                },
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
            .unwrap_or("log");
        if action == "rollback" {
            let sha = arguments
                .get("sha")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("vault.history rollback requires sha".into())
                })?;
            let restored = self.vault.vcs.rollback(sha)?;
            if let Ok(mut db) = self.vault.db.lock() {
                let _ = db.index_workspace_markdown();
            }
            return Ok(ToolOutput::ok(serde_json::json!({
                "rolled_back_to": sha,
                "new_head": restored.sha,
            })));
        }
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .clamp(1, 100) as usize;
        let commits = self.vault.vcs.log(limit);
        Ok(ToolOutput::ok(serde_json::json!({
            "head": self.vault.vcs.head(),
            "commits": commits,
        })))
    }
}

/// `vault.sync` — sync shared memory & skills with a connected real Git remote across containers.
pub struct VaultSyncTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultSyncTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.sync".to_owned(),
            description: "Pull & push shared memory, notes, and skills with the attached real \
                Git remote (for multi-container / company fleets) and re-index the pure-Rust DB."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "message": {"type": "string", "description": "Optional Git commit message."}
                },
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let msg = arguments
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("sync primecortex shared vault");
        let report = self.vault.vcs.sync_with_git_remote(msg)?;
        if let Ok(mut db) = self.vault.db.lock() {
            let _ = db.index_workspace_markdown();
        }
        Ok(ToolOutput::ok(
            serde_json::to_value(report).unwrap_or_default(),
        ))
    }
}

/// `vault.link` — add a directed Knowledge Graph edge (e.g. `host:app-01 --runs--> service:postgres`)
/// inside the pure-Rust vault database and commit a VCS snapshot.
pub struct VaultLinkTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultLinkTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.link".to_owned(),
            description: "Record a directed Knowledge Graph relationship between two entities in \
                the shared pure-Rust vault (e.g. from='host:app-01', relation='runs', to='service:redis')."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "Source entity or note key."},
                    "relation": {"type": "string", "description": "Directed relation verb (e.g. runs, depends_on, connects_to, owns)."},
                    "to": {"type": "string", "description": "Target entity or note key."}
                },
                "required": ["from", "relation", "to"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let from = arguments
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let relation = arguments
            .get("relation")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let to = arguments
            .get("to")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if from.is_empty() || relation.is_empty() || to.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "vault.link requires non-empty 'from', 'relation', and 'to'".into(),
            ));
        }
        let edge = {
            let mut db = self
                .vault
                .db
                .lock()
                .map_err(|_| PrimeCortexError::Storage("vault db poisoned".into()))?;
            db.add_edge(from, relation, to)?
        };
        let commit = self.vault.vcs.commit(
            &self.vault.author,
            &format!("vault.link {from} -{relation}-> {to}"),
        )?;
        Ok(ToolOutput::ok(serde_json::json!({
            "edge": edge,
            "commit": commit.sha,
        })))
    }
}

/// `vault.graph` — inspect directed Knowledge Graph edges for an entity or list the full topology.
pub struct VaultGraphTool {
    vault: SharedVault,
}

#[async_trait]
impl Tool for VaultGraphTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vault.graph".to_owned(),
            description: "Query the pure-Rust vault Knowledge Graph: pass 'entity' to inspect \
                1-hop neighbors, or omit 'entity' to list all stored relationships."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "entity": {"type": "string", "description": "Optional entity name to filter neighbors."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let entity = arguments
            .get("entity")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let db = self
            .vault
            .db
            .lock()
            .map_err(|_| PrimeCortexError::Storage("vault db poisoned".into()))?;
        let edges = match entity {
            Some(e) => db.neighbors(e),
            None => db.all_edges(),
        };
        Ok(ToolOutput::ok(serde_json::json!({
            "entity": entity,
            "count": edges.len(),
            "edges": edges,
        })))
    }
}
