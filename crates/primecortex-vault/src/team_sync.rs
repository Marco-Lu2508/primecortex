//! Multi-container Team Collaboration & Shared Knowledge Sync (`team_sync`).
//!
//! Each team member runs their own isolated PrimeCortex instance or Docker
//! container with their own workspace and browser profile while automatically
//! synchronizing infrastructure changes, operational notes, runbooks, and
//! learned skills across the whole team (Hub or Peer-to-Peer over HTTP/JSON).

use crate::tools::SharedVault;
use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One synchronized team knowledge entry (e.g. a switch/VLAN change, incident note, or learned solution).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamKnowledgeEntry {
    pub id: String,
    pub path: String,
    pub title: String,
    pub topic: String,
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author: String,
    pub node_id: String,
    pub updated_at_unix: i64,
    pub sha256: String,
}

/// Persisted configuration for team knowledge synchronization (`<data_dir>/team-sync.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamSyncConfig {
    /// Display name of this user/teammate (e.g. "alice", "ops-lead").
    pub author: String,
    /// Unique identifier for this container/host node.
    pub node_id: String,
    /// Optional central Team Knowledge Hub URL (e.g. `http://primecortex-hub:8765`).
    #[serde(default)]
    pub hub_url: Option<String>,
    /// Optional peer PrimeCortex URLs for direct P2P sync.
    #[serde(default)]
    pub peers: Vec<String>,
    /// Shared bearer secret protecting `/api/team/*` sync calls.
    #[serde(default)]
    pub token: Option<String>,
    /// Whether automatic background sync & push-on-write is enabled.
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    /// Last successful sync unix timestamp.
    #[serde(default)]
    pub last_sync_unix: i64,
}

fn default_true() -> bool {
    true
}

impl Default for TeamSyncConfig {
    fn default() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "node-local".to_owned());
        Self {
            author: std::env::var("PRIMECORTEX_TEAM_AUTHOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| host.clone()),
            node_id: std::env::var("PRIMECORTEX_TEAM_NODE_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(host),
            hub_url: std::env::var("PRIMECORTEX_TEAM_HUB_URL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            peers: std::env::var("PRIMECORTEX_TEAM_PEERS")
                .ok()
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            token: std::env::var("PRIMECORTEX_TEAM_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            auto_sync: true,
            last_sync_unix: 0,
        }
    }
}

/// Sanitized view of `TeamSyncConfig` (masks the shared token).
#[derive(Debug, Clone, Serialize)]
pub struct TeamSyncStatus {
    pub author: String,
    pub node_id: String,
    pub hub_url: Option<String>,
    pub peers: Vec<String>,
    pub has_token: bool,
    pub auto_sync: bool,
    pub last_sync_unix: i64,
    pub entry_count: usize,
}

/// Result of one bidirectional sync round with hub/peers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TeamSyncReport {
    pub pushed: usize,
    pub pulled: usize,
    pub total_entries: usize,
    pub synced_targets: Vec<String>,
    pub errors: Vec<String>,
}

/// Pure-Rust shared team knowledge store backed by `<data_dir>/team-knowledge.json`
/// and mirrored into the local `SharedVault` (BM25 + Knowledge Graph + VCS).
#[derive(Clone)]
pub struct TeamSyncStore {
    data_dir: PathBuf,
    vault: Option<SharedVault>,
    cfg: Arc<Mutex<TeamSyncConfig>>,
    entries: Arc<Mutex<BTreeMap<String, TeamKnowledgeEntry>>>,
}

impl TeamSyncStore {
    /// Open or initialize the team sync store under `data_dir`, optionally linked to `vault`.
    pub fn open(data_dir: impl AsRef<Path>, vault: Option<SharedVault>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            PrimeCortexError::Storage(format!("team sync mkdir {}: {e}", data_dir.display()))
        })?;
        let cfg_path = data_dir.join("team-sync.json");
        let mut cfg = std::fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str::<TeamSyncConfig>(&s).ok())
            .unwrap_or_default();
        // Always honour explicit environment overrides (ideal for Docker Compose fleets).
        if let Ok(hub) = std::env::var("PRIMECORTEX_TEAM_HUB_URL")
            && !hub.trim().is_empty()
        {
            cfg.hub_url = Some(hub.trim().to_owned());
        }
        if let Ok(nid) = std::env::var("PRIMECORTEX_TEAM_NODE_ID")
            && !nid.trim().is_empty()
        {
            cfg.node_id = nid.trim().to_owned();
        }
        if let Ok(auth) = std::env::var("PRIMECORTEX_TEAM_AUTHOR")
            && !auth.trim().is_empty()
        {
            cfg.author = auth.trim().to_owned();
        }
        if let Ok(tok) = std::env::var("PRIMECORTEX_TEAM_TOKEN")
            && !tok.trim().is_empty()
        {
            cfg.token = Some(tok.trim().to_owned());
        }

        let entries_path = data_dir.join("team-knowledge.json");
        let list: Vec<TeamKnowledgeEntry> = std::fs::read_to_string(&entries_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut map = BTreeMap::new();
        for item in list {
            map.insert(item.id.clone(), item);
        }
        Ok(Self {
            data_dir,
            vault,
            cfg: Arc::new(Mutex::new(cfg)),
            entries: Arc::new(Mutex::new(map)),
        })
    }

    /// Return sanitized sync status for UI/CLI.
    #[must_use]
    pub fn status(&self) -> TeamSyncStatus {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let entry_count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        TeamSyncStatus {
            author: cfg.author,
            node_id: cfg.node_id,
            hub_url: cfg.hub_url,
            peers: cfg.peers,
            has_token: cfg.token.as_deref().is_some_and(|s| !s.is_empty()),
            auto_sync: cfg.auto_sync,
            last_sync_unix: cfg.last_sync_unix,
            entry_count,
        }
    }

    /// Update configuration and persist atomically (`0o600` on Unix).
    pub fn update_config(
        &self,
        author: Option<String>,
        node_id: Option<String>,
        hub_url: Option<String>,
        peers: Option<Vec<String>>,
        token: Option<String>,
        auto_sync: Option<bool>,
    ) -> Result<TeamSyncStatus> {
        {
            let mut g = self
                .cfg
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team cfg lock poisoned".into()))?;
            if let Some(a) = author.filter(|s| !s.trim().is_empty()) {
                g.author = a.trim().to_owned();
            }
            if let Some(n) = node_id.filter(|s| !s.trim().is_empty()) {
                g.node_id = n.trim().to_owned();
            }
            if let Some(h) = hub_url {
                let t = h.trim().to_owned();
                g.hub_url = if t.is_empty() { None } else { Some(t) };
            }
            if let Some(p) = peers {
                g.peers = p
                    .into_iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(t) = token {
                let tr = t.trim().to_owned();
                g.token = if tr.is_empty() { None } else { Some(tr) };
            }
            if let Some(as_) = auto_sync {
                g.auto_sync = as_;
            }
            self.save_cfg_locked(&g)?;
        }
        Ok(self.status())
    }

    /// Verify bearer token on incoming `/api/team/*` requests when a token is configured.
    #[must_use]
    pub fn verify_token(&self, presented: Option<&str>) -> bool {
        let expected = self
            .cfg
            .lock()
            .ok()
            .and_then(|g| g.token.clone())
            .filter(|s| !s.is_empty());
        match expected {
            None => true,
            Some(exp) => presented.is_some_and(|p| p == exp),
        }
    }

    /// Publish a new or updated team knowledge entry locally (and mirror into the local vault).
    pub fn publish_local(
        &self,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        explicit_author: Option<&str>,
    ) -> Result<TeamKnowledgeEntry> {
        let title = title.trim();
        let body = body.trim();
        if title.is_empty() || body.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "team knowledge requires non-empty `title` and `body`".into(),
            ));
        }
        let topic = if topic.trim().is_empty() {
            "general"
        } else {
            topic.trim()
        };
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let author = explicit_author
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.author)
            .to_owned();
        let slug = slugify(title);
        let id = format!("{topic}/{slug}");
        let path = format!("notes/team/{topic}/{slug}.md");
        let now = chrono::Utc::now().timestamp();
        let sha256 = sha256_hex(&format!("{title}\n{topic}\n{body}\n{author}"));
        let entry = TeamKnowledgeEntry {
            id: id.clone(),
            path,
            title: title.to_owned(),
            topic: topic.to_owned(),
            body: body.to_owned(),
            tags,
            author,
            node_id: cfg.node_id,
            updated_at_unix: now,
            sha256,
        };
        self.ingest_entries(std::slice::from_ref(&entry))?;
        Ok(entry)
    }

    /// Merge remote or local entries (Last-Write-Wins by `updated_at_unix`, deduplicated by `sha256`).
    /// Returns the newly accepted/updated entries so callers can trigger proactive notifications!
    pub fn ingest_entries(
        &self,
        incoming: &[TeamKnowledgeEntry],
    ) -> Result<Vec<TeamKnowledgeEntry>> {
        let mut accepted = Vec::new();
        {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
            for item in incoming {
                let should_take = match map.get(&item.id) {
                    None => true,
                    Some(prev) => {
                        item.updated_at_unix > prev.updated_at_unix
                            || (item.updated_at_unix == prev.updated_at_unix
                                && item.sha256 != prev.sha256)
                    }
                };
                if should_take {
                    map.insert(item.id.clone(), item.clone());
                    accepted.push(item.clone());
                }
            }
            if !accepted.is_empty() {
                self.save_entries_locked(&map)?;
            }
        }
        // Mirror every accepted entry into the local RustVaultDb so BM25 + Graph search finds it immediately!
        if !accepted.is_empty()
            && let Some(ref vault) = self.vault
        {
            for item in &accepted {
                let mut full_tags = item.tags.clone();
                if !full_tags.iter().any(|t| t == "team") {
                    full_tags.push("team".to_owned());
                }
                let annotated_body = format!(
                    "# {}\n_Team-Update von {} ({})_\n\n{}\n",
                    item.title, item.author, item.node_id, item.body
                );
                let _ = vault.put_and_commit(
                    &item.path,
                    &item.title,
                    &item.topic,
                    &annotated_body,
                    full_tags,
                    &format!("team-sync: {}", item.title),
                );
            }
        }
        Ok(accepted)
    }

    /// List team entries updated strictly after `since_unix` (newest first, capped to `limit`).
    #[must_use]
    pub fn list_since(&self, since_unix: i64, limit: usize) -> Vec<TeamKnowledgeEntry> {
        let mut items: Vec<TeamKnowledgeEntry> = self
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| e.updated_at_unix > since_unix)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        items.sort_by_key(|a| std::cmp::Reverse(a.updated_at_unix));
        items.truncate(limit.clamp(1, 500));
        items
    }

    /// Search team entries by keyword across title, topic, body, tags, and author.
    #[must_use]
    pub fn search(
        &self,
        query: &str,
        topic: Option<&str>,
        limit: usize,
    ) -> Vec<TeamKnowledgeEntry> {
        let tokens: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| s.len() >= 2)
            .map(ToOwned::to_owned)
            .collect();
        let mut scored: Vec<(usize, TeamKnowledgeEntry)> = self
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| topic.is_none_or(|t| e.topic.eq_ignore_ascii_case(t)))
                    .filter_map(|e| {
                        if tokens.is_empty() {
                            return Some((1, e.clone()));
                        }
                        let hay = format!(
                            "{} {} {} {} {}",
                            e.title,
                            e.topic,
                            e.body,
                            e.author,
                            e.tags.join(" ")
                        )
                        .to_lowercase();
                        let hits = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
                        if hits > 0 {
                            Some((hits, e.clone()))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.updated_at_unix.cmp(&a.1.updated_at_unix))
        });
        scored
            .into_iter()
            .take(limit.clamp(1, 50))
            .map(|(_, e)| e)
            .collect()
    }

    /// Perform bidirectional HTTP sync (push local entries + pull remote entries) against
    /// the configured Team Hub and/or Peers.
    pub async fn sync_with_peers(&self) -> TeamSyncReport {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let mut targets: Vec<String> = Vec::new();
        if let Some(hub) = cfg.hub_url.clone() {
            targets.push(hub);
        }
        for p in &cfg.peers {
            if !targets.contains(p) {
                targets.push(p.clone());
            }
        }
        let mut report = TeamSyncReport::default();
        if targets.is_empty() {
            report.total_entries = self.entries.lock().map(|g| g.len()).unwrap_or(0);
            return report;
        }
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("primecortex-team-sync/0.1")
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                report.errors.push(format!("http client: {e}"));
                return report;
            }
        };
        let local_all: Vec<TeamKnowledgeEntry> = self
            .entries
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();

        for target in targets {
            let base = target.trim_end_matches('/');
            // 1. Push local knowledge batch
            let mut push_req = client
                .post(format!("{base}/api/team/knowledge"))
                .json(&serde_json::json!({ "entries": local_all }));
            if let Some(ref tok) = cfg.token {
                push_req = push_req.bearer_auth(tok);
            }
            match push_req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(v) = resp.json::<serde_json::Value>().await {
                        report.pushed +=
                            usize::try_from(v["accepted"].as_u64().unwrap_or(0)).unwrap_or(0);
                    }
                }
                Ok(resp) => {
                    report
                        .errors
                        .push(format!("push {base}: HTTP {}", resp.status()));
                    continue;
                }
                Err(e) => {
                    report.errors.push(format!("push {base}: {e}"));
                    continue;
                }
            }

            // 2. Pull remote knowledge since last sync
            let mut pull_req = client.get(format!(
                "{base}/api/team/knowledge?since={}",
                cfg.last_sync_unix
            ));
            if let Some(ref tok) = cfg.token {
                pull_req = pull_req.bearer_auth(tok);
            }
            match pull_req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(v) = resp.json::<serde_json::Value>().await
                        && let Ok(remote) =
                            serde_json::from_value::<Vec<TeamKnowledgeEntry>>(v["entries"].clone())
                        && let Ok(accepted) = self.ingest_entries(&remote)
                    {
                        report.pulled += accepted.len();
                    }
                    report.synced_targets.push(base.to_owned());
                }
                Ok(resp) => {
                    report
                        .errors
                        .push(format!("pull {base}: HTTP {}", resp.status()));
                }
                Err(e) => {
                    report.errors.push(format!("pull {base}: {e}"));
                }
            }
        }
        if !report.synced_targets.is_empty()
            && let Ok(mut g) = self.cfg.lock()
        {
            g.last_sync_unix = chrono::Utc::now().timestamp();
            let _ = self.save_cfg_locked(&g);
        }
        report.total_entries = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        report
    }

    /// Register `team.share` and `team.recall` agent tools into `registry`.
    pub fn register_tools(&self, registry: &mut ToolRegistry) {
        registry.register(Arc::new(TeamShareTool {
            store: self.clone(),
        }));
        registry.register(Arc::new(TeamRecallTool {
            store: self.clone(),
        }));
    }

    fn save_cfg_locked(&self, cfg: &TeamSyncConfig) -> Result<()> {
        let p = self.data_dir.join("team-sync.json");
        let tmp = self
            .data_dir
            .join(format!("team-sync.json.tmp.{}", std::process::id()));
        let body = serde_json::to_string_pretty(cfg)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize team cfg: {e}")))?;
        write_private(&tmp, body.as_bytes())?;
        std::fs::rename(&tmp, &p)
            .map_err(|e| PrimeCortexError::Storage(format!("rename team cfg: {e}")))?;
        Ok(())
    }

    fn save_entries_locked(&self, map: &BTreeMap<String, TeamKnowledgeEntry>) -> Result<()> {
        let p = self.data_dir.join("team-knowledge.json");
        let tmp = self
            .data_dir
            .join(format!("team-knowledge.json.tmp.{}", std::process::id()));
        let list: Vec<&TeamKnowledgeEntry> = map.values().collect();
        let body = serde_json::to_string_pretty(&list)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize team knowledge: {e}")))?;
        std::fs::write(&tmp, body)
            .map_err(|e| PrimeCortexError::Storage(format!("write team knowledge: {e}")))?;
        std::fs::rename(&tmp, &p)
            .map_err(|e| PrimeCortexError::Storage(format!("rename team knowledge: {e}")))?;
        Ok(())
    }
}

/// Agent tool `team.share`: publish an operational change, incident note, or learned solution to the team.
pub struct TeamShareTool {
    store: TeamSyncStore,
}

#[async_trait]
impl Tool for TeamShareTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "team.share".to_owned(),
            description: "Share an infrastructure change (e.g. switch/VLAN/firewall/server edit), \
                runbook, or learned solution into the shared Team Knowledge Base so every teammate's \
                PrimeCortex agent immediately knows about it."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short descriptive title (e.g. 'Core-Switch SW-01 Port 12 -> VLAN 40')." },
                    "topic": { "type": "string", "description": "Category (e.g. 'network', 'infra', 'incident', 'runbook', 'code')." },
                    "body": { "type": "string", "description": "Full details, exact changes, rollback notes, and impact." },
                    "tags": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["title", "body"]
            }),
            mutates: true,
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let title = arguments
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("team.share requires `title`".into()))?;
        let body = arguments
            .get("body")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("team.share requires `body`".into()))?;
        let topic = arguments
            .get("topic")
            .and_then(|v| v.as_str())
            .unwrap_or("infra");
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let entry = self.store.publish_local(title, topic, body, tags, None)?;
        let sync_report = self.store.sync_with_peers().await;
        Ok(ToolOutput::ok(serde_json::json!({
            "shared": entry,
            "sync": sync_report,
        })))
    }
}

/// Agent tool `team.recall`: search the shared Team Knowledge Base for teammate changes & runbooks.
pub struct TeamRecallTool {
    store: TeamSyncStore,
}

#[async_trait]
impl Tool for TeamRecallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "team.recall".to_owned(),
            description: "Search the shared Team Knowledge Base for infrastructure changes, \
                switch/server updates, incident reports, and solutions recorded by teammates."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords (e.g. 'SW-01 VLAN', 'proxmox backup')." },
                    "topic": { "type": "string", "description": "Optional category filter." },
                    "limit": { "type": "integer", "description": "Max results (default 10)." }
                },
                "required": ["query"]
            }),
            mutates: false,
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let topic = arguments.get("topic").and_then(|v| v.as_str());
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(10);
        // Pull latest updates from Hub/Peers before answering if configured.
        let _ = self.store.sync_with_peers().await;
        let hits = self.store.search(query, topic, limit);
        Ok(ToolOutput::ok(serde_json::json!({
            "count": hits.len(),
            "entries": hits,
        })))
    }
}

fn slugify(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect();
    if out.is_empty() {
        "note".to_owned()
    } else {
        out
    }
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        f.write_all(bytes)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_teammates_sync_switch_change_into_shared_vault() {
        let base = std::env::temp_dir().join(format!("pc-team-sync-{}", std::process::id()));
        let dir_a = base.join("node-a");
        let dir_b = base.join("node-b");
        let _ = std::fs::remove_dir_all(&base);

        let vault_a = SharedVault::open(dir_a.join("vault"), "alice").expect("va");
        let vault_b = SharedVault::open(dir_b.join("vault"), "bob").expect("vb");
        let store_a = TeamSyncStore::open(&dir_a, Some(vault_a)).expect("sa");
        let store_b = TeamSyncStore::open(&dir_b, Some(vault_b.clone())).expect("sb");

        store_a
            .update_config(
                Some("alice".into()),
                Some("container-a".into()),
                None,
                None,
                None,
                None,
            )
            .expect("cfg a");
        let entry = store_a
            .publish_local(
                "Core-Switch SW-01 Port 12 VLAN Change",
                "network",
                "Port 12 moved from VLAN 10 to VLAN 40 (Mgmt). Trunk verified.",
                vec!["switch".into(), "vlan40".into()],
                None,
            )
            .expect("publish");

        // Simulate Bob pulling Alice's team feed.
        let batch = store_a.list_since(0, 20);
        assert_eq!(batch.len(), 1);
        let accepted = store_b.ingest_entries(&batch).expect("ingest");
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].id, entry.id);

        // Bob's agent immediately finds Alice's switch change via team.recall AND vault BM25!
        let hits = store_b.search("SW-01 VLAN 40", Some("network"), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].author, "alice");
        let vhits = vault_b.search("SW-01 VLAN 40", None, 5);
        assert!(!vhits.is_empty(), "mirrored into local vault BM25");

        let _ = std::fs::remove_dir_all(&base);
    }
}
