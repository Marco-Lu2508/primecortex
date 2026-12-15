//! Proactive Agent Inbox & Autonomous Notifications ("Dot"-style agent-initiated messaging).
//!
//! Enables background routines, health monitors, team knowledge updates, and running
//! agent turns to proactively message the user — persisted in `<data_dir>/inbox.json`
//! and pushed live over SSE (`GET /api/inbox/stream`) + Browser Notification API.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use uuid::Uuid;

/// One proactive message initiated by the agent, a routine, a watcher, or a teammate update.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxMessage {
    pub id: String,
    pub title: String,
    pub body: String,
    /// `"info"` | `"warn"` | `"urgent"`
    pub priority: String,
    /// `"agent"` | `"routine"` | `"team"` | `"watcher"`
    pub source: String,
    /// Optional 1-click prompt to open in a live chat thread.
    #[serde(default)]
    pub action_prompt: Option<String>,
    /// Optional linked session id.
    #[serde(default)]
    pub session_id: Option<String>,
    pub created_at_unix: i64,
    #[serde(default)]
    pub read: bool,
}

/// Persistent + live-streaming proactive inbox store.
#[derive(Clone)]
pub struct InboxStore {
    path: PathBuf,
    items: Arc<Mutex<Vec<InboxMessage>>>,
    tx: broadcast::Sender<InboxMessage>,
}

const MAX_INBOX_ITEMS: usize = 200;

impl InboxStore {
    /// Open or create `<data_dir>/inbox.json`.
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = data_dir.as_ref();
        std::fs::create_dir_all(dir).map_err(|e| {
            PrimeCortexError::Storage(format!("inbox mkdir {}: {e}", dir.display()))
        })?;
        let path = dir.join("inbox.json");
        // CLI-38: a present-but-corrupt inbox file fails loudly —
        // silently starting empty would let the next `push` persist
        // over it and destroy every stored message. Absent file is
        // the only empty case.
        let items: Vec<InboxMessage> = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                PrimeCortexError::Storage(format!(
                    "parse inbox {}: {e}",
                    path.display()
                ))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(PrimeCortexError::Storage(format!(
                    "read inbox {}: {e}",
                    path.display()
                )));
            }
        };
        let (tx, _) = broadcast::channel(64);
        Ok(Self {
            path,
            items: Arc::new(Mutex::new(items)),
            tx,
        })
    }

    /// In-memory inbox (used for tests / stateless web state).
    #[must_use]
    pub fn in_memory() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            path: PathBuf::new(),
            items: Arc::new(Mutex::new(Vec::new())),
            tx,
        }
    }

    /// Subscribe to real-time proactive messages pushed by agents/watchers.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<InboxMessage> {
        self.tx.subscribe()
    }

    /// Push a new proactive message, persist it, and broadcast it live to connected UIs.
    pub fn push(
        &self,
        title: impl Into<String>,
        body: impl Into<String>,
        priority: &str,
        source: &str,
        action_prompt: Option<String>,
        session_id: Option<String>,
    ) -> Result<InboxMessage> {
        let title = title.into().trim().to_owned();
        let body = body.into().trim().to_owned();
        if title.is_empty() || body.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "inbox message requires non-empty title and body".into(),
            ));
        }
        let prio = match priority.trim().to_ascii_lowercase().as_str() {
            "urgent" | "high" => "urgent",
            "warn" | "warning" => "warn",
            _ => "info",
        };
        let msg = InboxMessage {
            id: Uuid::new_v4().to_string(),
            title,
            body,
            priority: prio.to_owned(),
            source: source.to_owned(),
            action_prompt: action_prompt.filter(|s| !s.trim().is_empty()),
            session_id,
            created_at_unix: chrono::Utc::now().timestamp(),
            read: false,
        };
        {
            let mut g = self
                .items
                .lock()
                .map_err(|_| PrimeCortexError::Storage("inbox lock poisoned".into()))?;
            g.insert(0, msg.clone());
            if g.len() > MAX_INBOX_ITEMS {
                g.truncate(MAX_INBOX_ITEMS);
            }
            self.persist_locked(&g)?;
        }
        let _ = self.tx.send(msg.clone());
        Ok(msg)
    }

    /// List messages newest first.
    #[must_use]
    pub fn list(&self, unread_only: bool) -> Vec<InboxMessage> {
        self.items
            .lock()
            .map(|g| {
                g.iter()
                    .filter(|m| !unread_only || !m.read)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Count unread proactive messages.
    #[must_use]
    pub fn unread_count(&self) -> usize {
        self.items
            .lock()
            .map(|g| g.iter().filter(|m| !m.read).count())
            .unwrap_or(0)
    }

    /// Mark one message as read.
    pub fn mark_read(&self, id: &str) -> Result<bool> {
        let mut g = self
            .items
            .lock()
            .map_err(|_| PrimeCortexError::Storage("inbox lock poisoned".into()))?;
        let mut changed = false;
        for m in g.iter_mut() {
            if m.id == id && !m.read {
                m.read = true;
                changed = true;
            }
        }
        if changed {
            self.persist_locked(&g)?;
        }
        Ok(changed)
    }

    /// Mark all messages as read.
    pub fn mark_all_read(&self) -> Result<usize> {
        let mut g = self
            .items
            .lock()
            .map_err(|_| PrimeCortexError::Storage("inbox lock poisoned".into()))?;
        let mut n = 0usize;
        for m in g.iter_mut() {
            if !m.read {
                m.read = true;
                n += 1;
            }
        }
        if n > 0 {
            self.persist_locked(&g)?;
        }
        Ok(n)
    }

    /// Delete one message by id.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut g = self
            .items
            .lock()
            .map_err(|_| PrimeCortexError::Storage("inbox lock poisoned".into()))?;
        let before = g.len();
        g.retain(|m| m.id != id);
        let removed = g.len() != before;
        if removed {
            self.persist_locked(&g)?;
        }
        Ok(removed)
    }

    /// Register the `notify.user` agent tool so the agent can proactively reach out to the user.
    pub fn register_tools(&self, registry: &mut ToolRegistry) {
        registry.register(Arc::new(NotifyUserTool {
            store: self.clone(),
        }));
    }

    fn persist_locked(&self, items: &[InboxMessage]) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let raw = serde_json::to_string_pretty(items)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize inbox: {e}")))?;
        std::fs::write(&tmp, raw)
            .map_err(|e| PrimeCortexError::Storage(format!("write inbox: {e}")))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| PrimeCortexError::Storage(format!("rename inbox: {e}")))?;
        Ok(())
    }
}

/// Built-in agent tool `notify.user` — proactively sends a message/alert into the user's Inbox.
pub struct NotifyUserTool {
    store: InboxStore,
}

#[async_trait]
impl Tool for NotifyUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "notify.user".to_owned(),
            description: "Proactively send a message, briefing, or alert into the user's PrimeCortex \
                Inbox (with live UI notification badge & optional 1-click follow-up prompt). Use this \
                during background routines, completed long-running tasks, or important team/infra alerts."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short notification headline." },
                    "body": { "type": "string", "description": "Concise message body with key findings or next steps." },
                    "priority": { "type": "string", "enum": ["info", "warn", "urgent"] },
                    "action_prompt": { "type": "string", "description": "Optional 1-click prompt to open in chat." }
                },
                "required": ["title", "body"]
            }),
            mutates: true,
            requires_approval: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let title = arguments
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("notify.user requires `title`".into()))?;
        let body = arguments
            .get("body")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("notify.user requires `body`".into()))?;
        let priority = arguments
            .get("priority")
            .and_then(|v| v.as_str())
            .unwrap_or("info");
        let action_prompt = arguments
            .get("action_prompt")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let msg = self.store.push(
            title,
            body,
            priority,
            "agent",
            action_prompt,
            Some(ctx.session_id.clone()),
        )?;
        Ok(ToolOutput::ok(serde_json::json!({
            "delivered": true,
            "message": msg,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn proactive_inbox_persists_broadcasts_and_marks_read() {
        let dir = std::env::temp_dir().join(format!("pc-inbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = InboxStore::open(&dir).expect("open");
        let mut rx = store.subscribe();

        let msg = store
            .push(
                "Switch Alert",
                "Core-Switch SW-01 Port 12 moved to VLAN 40 by teammate.",
                "warn",
                "team",
                Some("Inspect VLAN 40 routing impact".into()),
                None,
            )
            .expect("push");
        assert_eq!(store.unread_count(), 1);
        let live = rx.recv().await.expect("live broadcast");
        assert_eq!(live.id, msg.id);

        // Reload from disk preserves unread message.
        let reloaded = InboxStore::open(&dir).expect("reopen");
        assert_eq!(reloaded.unread_count(), 1);
        assert!(reloaded.mark_read(&msg.id).expect("mark read"));
        assert_eq!(reloaded.unread_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inbox_rejects_empty_inputs_and_supports_mark_all_read_and_delete() {
        let store = InboxStore::in_memory();
        assert!(store.push("", "body", "info", "agent", None, None).is_err());
        assert!(
            store
                .push("title", "   ", "info", "agent", None, None)
                .is_err()
        );

        let m1 = store
            .push("A", "Body A", "urgent", "watcher", None, None)
            .expect("m1");
        let m2 = store
            .push("B", "Body B", "unknown-prio", "team", None, None)
            .expect("m2");
        assert_eq!(m1.priority, "urgent");
        assert_eq!(m2.priority, "info");
        assert_eq!(store.unread_count(), 2);

        let marked = store.mark_all_read().expect("mark all");
        assert_eq!(marked, 2);
        assert_eq!(store.unread_count(), 0);
        assert!(store.list(true).is_empty());
        assert_eq!(store.list(false).len(), 2);

        assert!(store.delete(&m1.id).expect("del"));
        assert!(!store.delete("nonexistent").expect("del missing"));
        assert_eq!(store.list(false).len(), 1);
    }

    /// CLI-38: a present-but-corrupt `inbox.json` must fail `open`
    /// loudly instead of silently becoming an empty inbox whose next
    /// `push` persists over (destroys) every stored message.
    #[test]
    fn inbox_open_errors_on_corrupt_file() {
        let dir = std::env::temp_dir().join(format!(
            "pc-inbox-corrupt-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("inbox.json"), "{not json").expect("write corrupt");
        let err = match InboxStore::open(&dir) {
            Ok(_) => panic!("corrupt inbox must be reported"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("inbox"),
            "error names the inbox store: {err}"
        );
        // The corrupt bytes are untouched until an operator acts.
        assert_eq!(
            std::fs::read_to_string(dir.join("inbox.json")).expect("reread"),
            "{not json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
