//! LEARN-9: durable memory writes planted after untrusted content.
//!
//! `memory.add` with kind `preference`/`lesson` (or the injection
//! shaping `playbook` tag) in a turn whose [`TurnProvenance`] has
//! ingested untrusted content (web/browser/MCP results, reads outside
//! the workspace) is **quarantined** by the dispatcher: the entry is
//! stored with the [`QUARANTINED_TAG`] flag (and, for lessons, no
//! injectable lesson record is written yet), so it can never render
//! as a standing preference, lesson or playbook bullet. Quarantine
//! replaces a mid-turn approval prompt for this shape: a headless
//! turn has no approver to ask, and denying the write outright would
//! silently drop a legitimate user-directed save along with planted
//! ones. Release is explicit and human-owned: the approval-gated
//! `memory.confirm` tool (CLI/web approval path) calls
//! [`confirm_quarantined_entry`], which strips the flag and, for
//! lessons, writes the lesson record with the stashed trigger.
//!
//! `memory.forget` carries `requires_approval: true` in its
//! definition (the static floor the guardrails already enforce):
//! deleting durable entries is never the model's unilateral call.
//!
//! The marker argument ([`QUARANTINE_ARG`]) is dispatcher-owned: the
//! turn loop inserts it (see `agent/turn.rs`) when the predicate
//! fires and `MemoryAddTool` honours it. A model-supplied marker can
//! only quarantine its own write, never release one — release always
//! goes through the approval-gated confirm path above. Code Mode
//! inner calls cannot be re-marked (the gate returns a verdict, not
//! rewritten args), so the gate instead forces approval for this
//! shape (see `agent/gate.rs`).

use primecortex_memory::MemoryStore;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{MemoryKind, Result, ToolCall, ToolDefinition, ToolOutput};
use std::sync::{Arc, Mutex};

/// Tag stored on quarantined entries. Preference rendering suppresses
/// it (`profile::preference_suppressed`), playbook loading filters
/// it, and lessons are not written as records until confirmation.
pub const QUARANTINED_TAG: &str = "quarantined";

/// Dispatcher-owned argument key marking a `memory.add` call whose
/// write must be quarantined (see module docs).
pub const QUARANTINE_ARG: &str = "__quarantined_after_untrusted";

/// Stashed lesson trigger tag written alongside a quarantined lesson
/// entry so confirmation can restore the caller's retrieval trigger
/// (`qlesson-trigger=<trigger>`; scope is re-derived at confirm time
/// from the confirming workspace, like an unscoped fresh write).
const LESSON_TRIGGER_TAG_PREFIX: &str = "qlesson-trigger=";

/// Whether a `memory.add` of durable, injection-shaping content in
/// this turn's provenance must be quarantined: kind `preference` or
/// `lesson`, or the `playbook` tag (playbook loading is tag-only),
/// while the turn has ingested untrusted content.
#[must_use]
pub fn memory_add_needs_quarantine(
    tool: &str,
    arguments: &serde_json::Value,
    provenance: &crate::guardrails::TurnProvenance,
) -> bool {
    if tool != "memory.add" || !provenance.has_untrusted() {
        return false;
    }
    let kind = arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("fact");
    let shaping_kind = matches!(
        kind.to_ascii_lowercase().as_str(),
        "preference" | "lesson"
    );
    let playbook_tagged = arguments
        .get("tags")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|tags| {
            tags.iter()
                .filter_map(serde_json::Value::as_str)
                .any(|t| t.eq_ignore_ascii_case("playbook"))
        });
    shaping_kind || playbook_tagged
}

/// Mark one prepared tool call for quarantine (dispatcher-owned; an
/// existing model-supplied value is overwritten).
pub fn mark_call_quarantined(call: &mut ToolCall) {
    if let Some(obj) = call.arguments.as_object_mut() {
        obj.insert(
            QUARANTINE_ARG.to_owned(),
            serde_json::Value::Bool(true),
        );
    }
}

/// Whether `arguments` carry the dispatcher quarantine marker.
#[must_use]
pub fn quarantine_requested(arguments: &serde_json::Value) -> bool {
    arguments.get(QUARANTINE_ARG).and_then(serde_json::Value::as_bool) == Some(true)
}

/// Tags to add to a quarantined entry of `kind` (trigger stash for
/// lessons; empty for other kinds).
#[must_use]
pub fn quarantine_tags(kind: MemoryKind, arguments: &serde_json::Value) -> Vec<String> {
    let mut tags = vec![QUARANTINED_TAG.to_owned()];
    if kind == MemoryKind::Lesson {
        let trigger = arguments
            .get("trigger")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("task_start");
        tags.push(format!("{LESSON_TRIGGER_TAG_PREFIX}{trigger}"));
    }
    tags
}

/// Whether a stored entry is quarantined (the [`QUARANTINED_TAG`]).
#[must_use]
pub fn entry_is_quarantined(
    entry: &primecortex_types::MemoryEntry,
) -> bool {
    entry
        .tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case(QUARANTINED_TAG))
}

/// Outcome of [`confirm_quarantined_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmOutcome {
    /// The entry existed and was quarantined (now released).
    pub confirmed: bool,
    /// Lesson record id written on release of a lesson entry.
    pub lesson_id: Option<String>,
}

/// Release a quarantined entry (human confirmation): strip the
/// quarantine tags and persist, then — for lesson entries — write
/// the injectable lesson record with the stashed trigger. A missing
/// or non-quarantined id is an honest no-op (`confirmed: false`),
/// never a fabricated success.
pub fn confirm_quarantined_entry(
    store: &MemoryStore,
    ctx: &ToolContext,
    id: &str,
) -> Result<ConfirmOutcome> {
    let Some(mut entry) = store.get(id)? else {
        return Ok(ConfirmOutcome {
            confirmed: false,
            lesson_id: None,
        });
    };
    if !entry_is_quarantined(&entry) {
        return Ok(ConfirmOutcome {
            confirmed: false,
            lesson_id: None,
        });
    }
    let trigger = entry
        .tags
        .iter()
        .filter_map(|t| t.strip_prefix(LESSON_TRIGGER_TAG_PREFIX))
        .next()
        .map(str::to_owned);
    entry.tags.retain(|t| {
        !t.eq_ignore_ascii_case(QUARANTINED_TAG)
            && !t.starts_with(LESSON_TRIGGER_TAG_PREFIX)
    });
    store.upsert(&entry)?;
    let lesson_id = if entry.kind == MemoryKind::Lesson {
        let mut args = serde_json::json!({});
        if let Some(trigger) = trigger {
            args["trigger"] = serde_json::Value::String(trigger);
        }
        Some(crate::memory_lesson::write_lesson_record(
            store,
            ctx,
            &args,
            &entry.text,
        )?)
    } else {
        None
    };
    Ok(ConfirmOutcome {
        confirmed: true,
        lesson_id,
    })
}

/// `memory.confirm` — release a quarantined entry after human
/// approval (the definition carries the approval floor, so the
/// model can request release but only a human approver grants it).
pub struct MemoryConfirmTool {
    store: Arc<Mutex<MemoryStore>>,
}

impl MemoryConfirmTool {
    /// Build the tool over a shared memory store.
    #[must_use]
    pub fn new(store: Arc<Mutex<MemoryStore>>) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl Tool for MemoryConfirmTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory.confirm".to_owned(),
            description: "Release a quarantined memory entry (written after untrusted \
                 content in its turn) so it can be injected again. Requires approval: \
                 confirmation is a human decision, e.g. via the CLI/web approval path."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "UUID of the quarantined memory entry to release."}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(
        &self,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutput> {
        let id = arguments
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                primecortex_types::PrimeCortexError::InvalidInput(
                    "memory.confirm requires `id`".into(),
                )
            })?;
        let guard = self
            .store
            .lock()
            .map_err(|_| primecortex_types::PrimeCortexError::Storage("memory store lock poisoned".into()))?;
        let outcome = confirm_quarantined_entry(&guard, ctx, id)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "id": id,
            "confirmed": outcome.confirmed,
            "lesson_id": outcome.lesson_id,
        })))
    }
}

/// Register the approval-gated `memory.confirm` tool.
pub fn register_memory_confirm_tool(
    registry: &mut ToolRegistry,
    store: &Arc<Mutex<MemoryStore>>,
) {
    registry.register(Arc::new(MemoryConfirmTool::new(Arc::clone(store))));
}

#[cfg(test)]
#[path = "memory_quarantine_tests.rs"]
mod tests;
