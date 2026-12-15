//! `todo.list` — structured per-session task tracker (Hermes `todo_list` parity).
//!
//! Keeps an ordered checklist of `{id, content, status}` items keyed by
//! `ToolContext::session_id` in memory so the agent can plan, track, and
//! report multi-step work cleanly without polluting workspace files.

use super::path::optional_string;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Hard cap on items per session todo list.
const MAX_TODO_ITEMS: usize = 100;

/// One task item inside a session's todo list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// Short stable identifier (auto-filled if empty).
    pub id: String,
    /// Imperative task description.
    pub content: String,
    /// `pending` | `in_progress` | `completed` | `cancelled`.
    #[serde(default = "default_status")]
    pub status: String,
}

fn default_status() -> String {
    "pending".to_owned()
}

fn valid_status(status: &str) -> bool {
    matches!(
        status,
        "pending" | "in_progress" | "completed" | "cancelled"
    )
}

static TODOS: LazyLock<Mutex<HashMap<String, Vec<TodoItem>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `todo.list` — read or update the structured task checklist for the current session.
pub struct TodoListTool;

#[async_trait]
impl Tool for TodoListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "todo.list".to_owned(),
            description: "Read or update the structured task checklist for the current session. \
                 Use `action: \"read\"` to inspect current items, or `action: \"write\"` with \
                 `todos` (or `merge: true` to update matching ids) to plan and track multi-step \
                 work."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["read", "write"],
                        "description": "Whether to read or replace/merge the todo list (default: write when `todos` is given, else read)."
                    },
                    "todos": {
                        "type": "array",
                        "description": "List of todo items with id, content, and status (pending|in_progress|completed|cancelled).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "content": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"]}
                            },
                            "required": ["content"]
                        }
                    },
                    "merge": {
                        "type": "boolean",
                        "description": "When true with action=write, merge by id into existing items instead of replacing the list (default false)."
                    }
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let action = optional_string(&arguments, "action")?;
        let has_todos = arguments.get("todos").is_some_and(|v| !v.is_null());
        let mode = match action.as_deref() {
            Some("read") => "read",
            Some("write") => "write",
            Some(other) => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "todo.list unknown action: {other} (expected read or write)"
                )));
            }
            None => {
                if has_todos {
                    "write"
                } else {
                    "read"
                }
            }
        };

        if mode == "read" {
            // Poisoned lock: the map is plain data, recovering the
            // inner value keeps the tool usable instead of panicking.
            let guard = TODOS.lock().unwrap_or_else(|e| e.into_inner());
            let items = guard.get(&ctx.session_id).cloned().unwrap_or_default();
            return Ok(ToolOutput::ok(summary_json(&items)));
        }

        let raw_items = arguments
            .get("todos")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput(
                    "todo.list `todos` array is required for action=write".to_owned(),
                )
            })?;
        if raw_items.len() > MAX_TODO_ITEMS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "todo.list accepts at most {MAX_TODO_ITEMS} items"
            )));
        }

        let mut parsed: Vec<TodoItem> = Vec::with_capacity(raw_items.len());
        for (idx, item) in raw_items.iter().enumerate() {
            let content = item
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput(format!(
                        "todo.list item {idx} must have non-empty `content`"
                    ))
                })?
                .to_owned();
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("t{}", idx + 1));
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("pending")
                .to_ascii_lowercase();
            if !valid_status(&status) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "todo.list item {id} has invalid status `{status}`"
                )));
            }
            parsed.push(TodoItem {
                id,
                content,
                status,
            });
        }

        let merge = arguments
            .get("merge")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Poisoned-lock recovery as in the read path above.
        let mut guard = TODOS.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(ctx.session_id.clone()).or_default();
        if merge {
            for incoming in parsed {
                if let Some(existing) = list.iter_mut().find(|t| t.id == incoming.id) {
                    *existing = incoming;
                } else if list.len() < MAX_TODO_ITEMS {
                    list.push(incoming);
                }
            }
        } else {
            *list = parsed;
        }
        let snapshot = list.clone();
        Ok(ToolOutput::ok(summary_json(&snapshot)))
    }
}

fn summary_json(items: &[TodoItem]) -> serde_json::Value {
    let pending = items.iter().filter(|i| i.status == "pending").count();
    let in_progress = items.iter().filter(|i| i.status == "in_progress").count();
    let completed = items.iter().filter(|i| i.status == "completed").count();
    serde_json::json!({
        "items": items,
        "counts": {
            "total": items.len(),
            "pending": pending,
            "in_progress": in_progress,
            "completed": completed,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(id: &str) -> ToolContext {
        ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: id.to_owned(),
        }
    }

    #[tokio::test]
    async fn write_merge_and_read_per_session() {
        let tool = TodoListTool;
        let c = ctx("todo-test-1");
        let out = tool
            .run(
                &c,
                serde_json::json!({
                    "todos": [
                        {"id": "1", "content": "Inspect code", "status": "in_progress"},
                        {"id": "2", "content": "Run tests", "status": "pending"}
                    ]
                }),
            )
            .await
            .expect("write");
        assert_eq!(out.content["counts"]["total"], serde_json::json!(2));
        assert_eq!(out.content["counts"]["in_progress"], serde_json::json!(1));

        let out = tool
            .run(
                &c,
                serde_json::json!({
                    "action": "write",
                    "merge": true,
                    "todos": [
                        {"id": "1", "content": "Inspect code", "status": "completed"},
                        {"id": "3", "content": "Commit", "status": "pending"}
                    ]
                }),
            )
            .await
            .expect("merge");
        assert_eq!(out.content["counts"]["total"], serde_json::json!(3));
        assert_eq!(out.content["counts"]["completed"], serde_json::json!(1));

        let read = tool.run(&c, serde_json::json!({})).await.expect("read");
        assert_eq!(read.content["items"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn rejects_invalid_status() {
        let tool = TodoListTool;
        let err = tool
            .run(
                &ctx("todo-test-invalid"),
                serde_json::json!({
                    "todos": [{"content": "bad", "status": "bogus"}]
                }),
            )
            .await
            .expect_err("invalid status");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
    }
}
