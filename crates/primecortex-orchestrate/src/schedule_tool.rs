//! LLM-callable `schedule.manage` tool (Hermes `cronjob_manage` parity).
//!
//! Lets the model list, create, pause, resume, and delete scheduled cron jobs
//! inside the persistent [`JobRegistry`] directly during a turn.

use crate::schedule::{JobRegistry, NewJob};
use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::sync::Arc;

/// `schedule.manage` — manage recurring cron jobs backed by [`JobRegistry`].
pub struct ScheduleManageTool {
    registry: Arc<JobRegistry>,
}

impl ScheduleManageTool {
    /// Wrap a [`JobRegistry`].
    #[must_use]
    pub fn new(registry: Arc<JobRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for ScheduleManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "schedule.manage".to_owned(),
            description: "Manage recurring scheduled cron jobs (`action: list | create | pause | \
                 resume | delete`). Supports IANA timezones (e.g. `Europe/Berlin`) and `context_from` \
                 job chaining."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "create", "pause", "resume", "delete"]},
                    "id": {"type": "string", "description": "Job id (required for pause/resume/delete)."},
                    "label": {"type": "string", "description": "Human label (required for create)."},
                    "cron": {"type": "string", "description": "Cron expression (e.g. '0 9 * * 1-5')."},
                    "zone": {"type": "string", "description": "IANA timezone (default 'UTC')."},
                    "prompt": {"type": "string", "description": "Prompt executed when the job fires."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("schedule.manage requires `action`".into())
            })?;
        match action {
            "list" => {
                let jobs = self
                    .registry
                    .list()
                    .await
                    .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
                let rows: Vec<serde_json::Value> = jobs
                    .iter()
                    .map(|j| {
                        serde_json::json!({
                            "id": j.id,
                            "label": j.label,
                            "cron": j.expression,
                            "zone": j.zone,
                            "paused": j.is_paused(),
                            "prompt": j.payload.prompt,
                        })
                    })
                    .collect();
                Ok(ToolOutput::ok(
                    serde_json::json!({ "jobs": rows, "count": rows.len() }),
                ))
            }
            "create" => {
                let label = arguments
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "schedule.manage create requires `label`".into(),
                        )
                    })?;
                let cron = arguments
                    .get("cron")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "schedule.manage create requires `cron`".into(),
                        )
                    })?;
                let zone = arguments
                    .get("zone")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("UTC");
                let prompt = arguments
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "schedule.manage create requires `prompt`".into(),
                        )
                    })?;
                let job = self
                    .registry
                    .create(NewJob::new(label, cron, zone, prompt))
                    .await
                    .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "id": job.id,
                    "label": job.label,
                    "cron": job.expression,
                    "zone": job.zone,
                })))
            }
            "pause" => {
                let id = req_id(&arguments)?;
                let job = self
                    .registry
                    .pause(id)
                    .await
                    .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
                Ok(ToolOutput::ok(
                    serde_json::json!({ "id": job.id, "paused": true }),
                ))
            }
            "resume" => {
                let id = req_id(&arguments)?;
                let job = self
                    .registry
                    .resume(id)
                    .await
                    .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
                Ok(ToolOutput::ok(
                    serde_json::json!({ "id": job.id, "paused": false }),
                ))
            }
            "delete" => {
                let id = req_id(&arguments)?;
                let removed = self
                    .registry
                    .remove(id)
                    .await
                    .map_err(|e| PrimeCortexError::Tool(e.to_string()))?;
                Ok(ToolOutput::ok(
                    serde_json::json!({ "id": id, "deleted": removed }),
                ))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "schedule.manage unknown action: {other}"
            ))),
        }
    }
}

fn req_id(arguments: &serde_json::Value) -> Result<&str> {
    arguments
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PrimeCortexError::InvalidInput("schedule.manage requires `id`".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schedule_manage_tool_lifecycle() {
        let reg = Arc::new(JobRegistry::in_memory());
        let tool = ScheduleManageTool::new(reg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-sched".into(),
        };

        let created = tool
            .run(
                &ctx,
                serde_json::json!({
                    "action": "create",
                    "label": "morning-brief",
                    "cron": "0 8 * * *",
                    "zone": "Europe/Berlin",
                    "prompt": "Summarize overnight updates"
                }),
            )
            .await
            .expect("create");
        let id = created.content["id"].as_str().unwrap().to_owned();

        let listed = tool
            .run(&ctx, serde_json::json!({"action": "list"}))
            .await
            .expect("list");
        assert_eq!(listed.content["count"], serde_json::json!(1));

        let paused = tool
            .run(&ctx, serde_json::json!({"action": "pause", "id": id}))
            .await
            .expect("pause");
        assert_eq!(paused.content["paused"], serde_json::json!(true));

        let resumed = tool
            .run(&ctx, serde_json::json!({"action": "resume", "id": id}))
            .await
            .expect("resume");
        assert_eq!(resumed.content["paused"], serde_json::json!(false));

        let deleted = tool
            .run(&ctx, serde_json::json!({"action": "delete", "id": id}))
            .await
            .expect("delete");
        assert_eq!(deleted.content["deleted"], serde_json::json!(true));
    }
}
