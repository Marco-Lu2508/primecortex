//! Agentic lesson write for `memory.add` (kind=lesson, T32):
//! the tool ALSO stores an injectable lesson record in the same
//! store the turn attached, guarded like discovered lessons and
//! scoped by structure/subject unless the caller named a scope.
//! Written BEFORE the memory entry so a refused lesson
//! (secret/specificity/cap) leaves nothing behind.

use primecortex_memory::MemoryStore;
use primecortex_tools::ToolContext;
use primecortex_types::{PrimeCortexError, Result};

/// Guard, scope-resolve and store one agent-reported lesson.
/// Returns the stored lesson id (an existing id on dedupe).
pub(crate) fn write_lesson_record(
    guard: &MemoryStore,
    ctx: &ToolContext,
    arguments: &serde_json::Value,
    text: &str,
) -> Result<String> {
    let guarded = crate::agent::guard_discovered_text(text, "", &ctx.cwd).ok_or_else(|| {
        PrimeCortexError::InvalidInput(
            "memory.add lesson refused: text carries a secret or is empty after \
             sanitizing paths/ports"
                .into(),
        )
    })?;
    let current_fp = primecortex_memory::workspace_scope(std::path::Path::new(&ctx.cwd));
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
                // store as a subject scope, precision-tagged with
                // the current workspace fingerprint.
                primecortex_memory::subject_scope(s, current_fp.as_deref())
            } else {
                // Absolute/URL scopes would pin the lesson to one
                // temp instance — fall back to structure.
                current_fp.clone().unwrap_or_default()
            }
        })
        // T37 item 1: no explicit scope — derive the subject
        // the text names (an existing workspace executable or
        // file) and store `subj:<rel>` precision-tagged with
        // the writer fingerprint, so the lesson serves in any
        // later workspace where that subject exists. Without a
        // named subject, the exact structure fingerprint stands.
        .unwrap_or_else(|| {
            primecortex_memory::subject_named_in_text(text, std::path::Path::new(&ctx.cwd))
                .map(|subject| primecortex_memory::subject_scope(&subject, current_fp.as_deref()))
                .unwrap_or_else(|| current_fp.clone().unwrap_or_default())
        });
    let trigger = primecortex_memory::lessons::LessonTrigger::parse(
        arguments
            .get("trigger")
            .and_then(|v| v.as_str())
            .unwrap_or("task_start"),
    );
    let mut lesson = primecortex_memory::lessons::Lesson::new(
        guarded.clone(),
        primecortex_memory::lessons::LessonProvenance::agent_reported(
            ctx.session_id.clone(),
            ctx.session_id.clone(),
            chrono::Utc::now().timestamp(),
        ),
    );
    lesson.scope_glob = scope_glob;
    lesson.trigger = trigger;
    // T44: structure from the optional "When …:" prefix; the text
    // itself is kept verbatim (agent-written lessons are exempt
    // from the contrast gate — the agent is the evidence).
    lesson.structure = primecortex_memory::parse_when_prefix(&guarded);
    guard.upsert_lesson(&lesson)
}

#[cfg(test)]
#[path = "memory_lesson_t37_tests.rs"]
mod t37_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_tools::{CoreToolDeps, register_core_agent_tools};
    use primecortex_tools::ToolRegistry;
    use std::sync::{Arc, Mutex};

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "agent-tools-test".to_owned(),
        }
    }

    // T32: memory.add kind=lesson writes an injectable lesson
    // record into the same store (agent-reported provenance,
    // guarded, trigger-scoped), and a secret-bearing lesson is
    // refused whole. (Moved here from agent_tools.rs in the
    // size refactor; dispatch goes through the public registry.)
    #[tokio::test]
    async fn memory_add_lesson_writes_lesson_record() {
        let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
        let mut reg = ToolRegistry::new();
        register_core_agent_tools(
            &mut reg,
            &CoreToolDeps {
                memory_store: Some(Arc::clone(&mem)),
                ..Default::default()
            },
        );
        let out = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "1".into(),
                    name: "memory.add".into(),
                    arguments: serde_json::json!({
                        "text": "When `deploytool` stalls, retry it with `--timeout 30` flags directly",
                        "kind": "lesson",
                        "trigger": "task_start",
                    }),
                },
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
        let err = reg
            .dispatch(
                &ctx(),
                &primecortex_types::ToolCall {
                    id: "2".into(),
                    name: "memory.add".into(),
                    arguments: serde_json::json!({
                        "text": format!("When `deploytool` runs, pass {secret} as the value here"),
                        "kind": "lesson",
                    }),
                },
            )
            .await;
        assert!(err.is_err(), "secret-bearing lesson must be refused");
        let guard = mem.lock().expect("lock");
        assert_eq!(guard.count_lessons().expect("count"), 1, "nothing written");
    }
}
