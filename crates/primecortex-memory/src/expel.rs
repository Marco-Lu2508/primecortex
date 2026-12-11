//! ExpeL-style experience pool + insight operations (arXiv:2308.10144).
//!
//! - **Experience pool**: successful/failed trajectory pairs stored as
//!   ordinary memory entries tagged `expel:success` / `expel:failure`
//!   (plus `expel:<task>`), so the existing FTS/graph machinery serves
//!   retrieval unchanged.
//! - **Insights**: cross-trajectory lessons stored as
//!   `kind = insight` entries with an importance count. Operations:
//!   `ADD` (new insight, count starts at 2), `EDIT` (rewrite text,
//!   count unchanged), `UPVOTE` (+1), `DOWNVOTE` (−1; at 0 the insight
//!   is deleted). Counts persist in the `insight_count` column.
//! - **Extraction**: comparing a success/failure pair for the same
//!   task yields one insight. With a provider, the model drafts it
//!   (honestly labelled); without one, a deterministic heuristic
//!   template names the differing moves. The insight always enters
//!   at count 2 and must still earn its keep via recall ranking.

use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use std::sync::Arc;

/// Starting importance count for a fresh insight (ExpeL default).
pub const INSIGHT_START_COUNT: i32 = 2;
/// Tag prefix for successful pool trajectories.
pub const POOL_SUCCESS_TAG: &str = "expel:success";
/// Tag prefix for failed pool trajectories.
pub const POOL_FAILURE_TAG: &str = "expel:failure";

/// One insight operation (ExpeL insight extraction vocabulary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsightOp {
    /// Add a new insight (count starts at [`INSIGHT_START_COUNT`]).
    Add {
        /// Insight text.
        text: String,
    },
    /// Rewrite an existing insight's text (count unchanged).
    Edit {
        /// New text.
        text: String,
    },
    /// Increment the importance count.
    Upvote,
    /// Decrement; deletes the insight when the count reaches 0.
    Downvote,
}

/// Apply one insight operation to `store` for insight `id`
/// (`Add` ignores `id` and returns the new id).
///
/// Returns the surviving insight id, or `None` when a `Downvote`
/// deleted the entry. Errors: unknown id → `NotFound`; operating on
/// a non-insight entry → `InvalidInput`.
pub fn apply_insight_op(
    store: &crate::store::MemoryStore,
    id: Option<&str>,
    op: InsightOp,
) -> Result<Option<String>> {
    match op {
        InsightOp::Add { text } => {
            let mut entry = MemoryEntry::new(MemoryKind::Insight, text);
            entry.insight_count = Some(INSIGHT_START_COUNT);
            entry.importance = Some(7);
            let new_id = store.upsert(&entry)?;
            Ok(Some(new_id))
        }
        InsightOp::Edit { text } => {
            let id = require_insight_id(id)?;
            let mut entry = load_insight(store, id)?;
            entry.text = text;
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
        InsightOp::Upvote => {
            let id = require_insight_id(id)?;
            let mut entry = load_insight(store, id)?;
            entry.insight_count = Some(entry.insight_count.unwrap_or(INSIGHT_START_COUNT) + 1);
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
        InsightOp::Downvote => {
            let id = require_insight_id(id)?;
            let entry = load_insight(store, id)?;
            let next = entry.insight_count.unwrap_or(INSIGHT_START_COUNT) - 1;
            if next <= 0 {
                store.delete(id)?;
                return Ok(None);
            }
            let mut entry = entry;
            entry.insight_count = Some(next);
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
    }
}

fn require_insight_id(id: Option<&str>) -> Result<&str> {
    id.ok_or_else(|| {
        PrimeCortexError::InvalidInput("insight operation requires an insight id".to_owned())
    })
}

fn load_insight(store: &crate::store::MemoryStore, id: &str) -> Result<MemoryEntry> {
    let entry = store
        .get(id)?
        .ok_or_else(|| PrimeCortexError::NotFound(format!("memory entry not found: {id}")))?;
    if entry.kind != MemoryKind::Insight {
        return Err(PrimeCortexError::InvalidInput(format!(
            "memory entry {id} is kind={:?}, not insight",
            entry.kind
        )));
    }
    Ok(entry)
}

/// Record one trajectory in the experience pool. `success` selects the
/// tag; `task` scopes pairs (`expel:<task>`). Returns the entry id.
pub fn pool_add(
    store: &crate::store::MemoryStore,
    task: &str,
    summary: impl Into<String>,
    success: bool,
) -> Result<String> {
    let mut entry = MemoryEntry::new(
        if success {
            MemoryKind::Procedure
        } else {
            MemoryKind::Lesson
        },
        summary,
    );
    entry.tags = vec![
        if success {
            POOL_SUCCESS_TAG.to_owned()
        } else {
            POOL_FAILURE_TAG.to_owned()
        },
        format!("expel:{task}"),
    ];
    entry.importance = Some(if success { 5 } else { 8 });
    store.upsert(&entry)
}

/// Extract one insight from a success/failure pair for `task`.
///
/// - With `provider`: the model compares both summaries and drafts
///   the lesson (empty/failure → heuristic template).
/// - Without: deterministic template naming the success move.
///
/// The insight is stored via [`apply_insight_op`] `Add` (count 2)
/// and its id returned. Pair entries are linked `supports` from the
/// insight to the success (graph recall can surface them together).
pub async fn extract_insight_from_pair(
    store: &crate::store::MemoryStore,
    task: &str,
    success_summary: &str,
    failure_summary: &str,
    provider: Option<&Arc<dyn primecortex_provider::Provider>>,
) -> Result<String> {
    let drafted = match provider {
        Some(provider) => {
            let req = primecortex_provider::CompletionRequest {
                system: "You extract reusable insights (ExpeL style) by comparing a successful \
                         and a failed attempt at the same task. Output ONE short lesson \
                         (max 2 sentences) naming what the success did differently."
                    .to_owned(),
                messages: vec![primecortex_types::Message::user(format!(
                    "Task: {task}\nSuccess: {success_summary}\nFailure: {failure_summary}"
                ))],
                tools: Vec::new(),
                reasoning_effort: String::new(), // provider default (never hardcode max)
                max_tokens: None,
                response_format: None,
            };
            match provider.stream(req).await {
                Ok(mut stream) => {
                    use futures::StreamExt as _;
                    let mut text = String::new();
                    while let Some(event) = stream.next().await {
                        match event {
                            Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => {
                                text.push_str(&t);
                            }
                            Ok(_) => {}
                            Err(_) => {
                                text.clear();
                                break;
                            }
                        }
                    }
                    text.trim().to_owned()
                }
                Err(_) => String::new(),
            }
        }
        None => String::new(),
    };
    let text = if drafted.is_empty() {
        format!(
            "Insight for {task}: the successful run ({success_summary}) differed from the \
             failed run ({failure_summary}); prefer the successful move and avoid the \
             failed one."
        )
    } else {
        drafted.chars().take(500).collect()
    };
    let success_id = pool_add(store, task, success_summary.to_owned(), true)?;
    let _failure_id = pool_add(store, task, failure_summary.to_owned(), false)?;
    let insight_id = apply_insight_op(store, None, InsightOp::Add { text })?
        .ok_or_else(|| PrimeCortexError::Storage("insight add returned no id".to_owned()))?;
    // Graph link: insight supports the success entry (recall bonus).
    let _ = store.add_relation(
        &insight_id,
        crate::graph::RelationKind::Supports,
        &success_id,
        0.8,
    );
    Ok(insight_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn pair_yields_insight_at_count_two() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let id = extract_insight_from_pair(
            &store,
            "fix-flaky",
            "reproduced 20x then fixed the race",
            "patched blindly without reproducing",
            None,
        )
        .await
        .expect("insight");
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.kind, MemoryKind::Insight);
        assert_eq!(entry.insight_count, Some(2));
        assert!(entry.text.contains("fix-flaky"), "{}", entry.text);
    }

    #[tokio::test]
    async fn provider_drafted_insight_uses_model_text() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(FakeProvider::text_only(
            "Always reproduce races before patching.",
        ));
        let id = extract_insight_from_pair(
            &store,
            "flaky-tests",
            "reproduced and isolated",
            "guessed a fix",
            Some(&provider),
        )
        .await
        .expect("insight");
        let entry = store.get(&id).expect("get").expect("row");
        assert!(entry.text.contains("reproduce races"), "{}", entry.text);
    }

    #[tokio::test]
    async fn downvotes_to_zero_delete_the_insight() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let id = apply_insight_op(
            &store,
            None,
            InsightOp::Add {
                text: "temporary insight".to_owned(),
            },
        )
        .expect("add")
        .expect("id");
        let kept = apply_insight_op(&store, Some(&id), InsightOp::Downvote)
            .expect("downvote 1")
            .expect("survives at 1");
        assert_eq!(kept, id);
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.insight_count, Some(1));
        let gone = apply_insight_op(&store, Some(&id), InsightOp::Downvote).expect("downvote 0");
        assert_eq!(gone, None);
        assert!(store.get(&id).expect("get").is_none(), "deleted at 0");
    }

    #[tokio::test]
    async fn upvote_and_edit_keep_count_semantics() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let id = apply_insight_op(
            &store,
            None,
            InsightOp::Add {
                text: "original wording".to_owned(),
            },
        )
        .expect("add")
        .expect("id");
        apply_insight_op(&store, Some(&id), InsightOp::Upvote).expect("upvote");
        apply_insight_op(
            &store,
            Some(&id),
            InsightOp::Edit {
                text: "rewritten wording".to_owned(),
            },
        )
        .expect("edit");
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.text, "rewritten wording");
        assert_eq!(
            entry.insight_count,
            Some(3),
            "2 start + 1 upvote, edit keeps count"
        );
    }
}
