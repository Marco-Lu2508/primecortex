//! HTTP route handlers grouped by area (`sessions`, `chat`,
//! `providers`, ...). Shared response helpers live here; child
//! modules `use super::*;` as the flat `web/mod.rs` did.

use super::*;

pub(crate) fn web_data_dir(state: &WebState) -> std::path::PathBuf {
    state
        .data_dir
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(&state.cwd))
}

pub(crate) fn store_err(e: &PrimeCortexError) -> (StatusCode, Json<serde_json::Value>) {
    let code = match e {
        PrimeCortexError::NotFound(_) => StatusCode::NOT_FOUND,
        // Honest "target not available here" (uninstalled agent,
        // no backend): semantically 422, never a bare 500.
        PrimeCortexError::Unsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
        PrimeCortexError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err_json(code, &e.to_string())
}

pub(crate) fn err_json(code: StatusCode, message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(serde_json::json!({"error": message})))
}

pub(crate) fn parse_id(text: &str) -> Result<SessionId, (StatusCode, Json<serde_json::Value>)> {
    text.parse::<SessionId>()
        .map_err(|_| err_json(StatusCode::BAD_REQUEST, "invalid session id"))
}

/// SSE frame for one UI event: `event: <kind>\ndata: <json>\n\n`.
pub(crate) fn sse_frame(event: &TurnUiEvent) -> String {
    let (name, payload) = match event {
        TurnUiEvent::TextDelta(t) => ("text_delta", serde_json::json!({"text": t})),
        TurnUiEvent::ThinkingDelta(t) => ("thinking_delta", serde_json::json!({"text": t})),
        TurnUiEvent::ReasoningUsage { reasoning_tokens } => (
            "reasoning_usage",
            serde_json::json!({"reasoning_tokens": reasoning_tokens}),
        ),
        TurnUiEvent::ToolStarted { tool, arguments } => (
            "tool_started",
            serde_json::json!({"tool": tool, "arguments": arguments}),
        ),
        TurnUiEvent::ToolFinished { tool, is_error } => (
            "tool_finished",
            serde_json::json!({"tool": tool, "is_error": is_error}),
        ),
        TurnUiEvent::ToolResult {
            tool,
            is_error,
            preview,
        } => (
            "tool_result",
            serde_json::json!({"tool": tool, "is_error": is_error, "preview": preview}),
        ),
        TurnUiEvent::ApprovalRequested {
            approval_id,
            tool,
            arguments,
        } => (
            "approval_requested",
            serde_json::json!({
                "approval_id": approval_id,
                "tool": tool,
                "arguments": arguments,
            }),
        ),
        TurnUiEvent::Done {
            text,
            tools_run,
            steps,
            finished_cleanly,
            stop_reason,
            cancelled,
            prompt_tokens,
            completion_tokens,
            reasoning_tokens,
        } => (
            "done",
            serde_json::json!({
                "text": text,
                "tools_run": tools_run,
                "steps": steps,
                "finished_cleanly": finished_cleanly,
                "stop_reason": stop_reason,
                "cancelled": cancelled,
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "reasoning_tokens": reasoning_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                },
            }),
        ),
        TurnUiEvent::Error { message } => ("error", serde_json::json!({"error": message})),
        TurnUiEvent::SelfRefineFeedback {
            round,
            feedback,
            continue_,
        } => (
            "self_refine_feedback",
            serde_json::json!({
                "round": round,
                "feedback": feedback,
                "continue": continue_,
            }),
        ),
        TurnUiEvent::RemoteSteer { from, text } => (
            "remote_steer",
            serde_json::json!({"from": from, "text": text}),
        ),
        TurnUiEvent::DelegationUpdated {
            id,
            agent_id,
            status,
            result,
            error,
        } => (
            "delegation_updated",
            serde_json::json!({
                "id": id,
                "agent_id": agent_id,
                "status": status,
                "result": result,
                "error": error,
            }),
        ),
    };
    format!("event: {name}\ndata: {payload}\n\n")
}

pub mod mcp;
pub mod remote;
pub mod sessions;

pub(crate) use mcp::*;
pub(crate) use remote::*;
pub(crate) use sessions::*;

pub mod assets;
pub mod attachments;
pub mod chat;
pub mod delegations;

pub(crate) use assets::*;
pub(crate) use attachments::*;
pub(crate) use chat::*;
pub(crate) use delegations::*;

pub mod admin;
pub mod inbox;
pub mod openai;
pub mod teams;

pub(crate) use admin::*;
pub(crate) use inbox::*;
pub(crate) use openai::*;
pub(crate) use teams::*;

pub mod provider_connect;
pub mod providers;
pub mod vault;

pub(crate) use provider_connect::*;
pub(crate) use providers::*;
pub(crate) use vault::*;

pub mod browser;
pub mod browser_data;
pub mod plugins;
pub mod terminal;

pub(crate) use browser::*;
pub(crate) use browser_data::*;
pub(crate) use plugins::*;
pub(crate) use terminal::*;

pub mod memory;
pub mod schedules;
pub mod skills;
pub mod workspace;

pub(crate) use memory::*;
pub(crate) use schedules::*;
pub(crate) use skills::*;
pub(crate) use workspace::*;
