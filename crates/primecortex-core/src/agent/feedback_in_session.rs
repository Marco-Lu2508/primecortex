//! T53 in-session feedback hook (extracted from `outcome.rs`
//! for the size cap): a leading `Feedback (...)` block on the
//! turn's last user message routes through the same verdict +
//! reflection path as `learning verdict`, at turn end.
//! Reviewer call runs outside the store lock; writes inside a
//! short lock (two-phase helpers in `feedback_store`).

use std::sync::Arc;

use primecortex_types::Message;

/// Apply the in-session feedback sequence for one finished
/// turn. No-op without a feedback block, stores, or reviewer.
pub(super) async fn apply_in_session_feedback(
    history: &[Message],
    session_id: &str,
    cwd: &str,
    reflections_store: &Option<Arc<crate::session_store::SessionStore>>,
    profile_store: &Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    reflector_provider: &Option<Arc<dyn primecortex_provider::Provider>>,
) {
    let Some(verdict) = crate::agent::lessons::feedback_prefix::in_session_verdict(history) else {
        return;
    };
    let (Some(sessions), Some(store)) = (reflections_store, profile_store) else {
        return;
    };
    if let Ok(guard) = store.lock() {
        let _ = crate::agent::lessons::verdict::record_session_verdict(
            &guard,
            sessions,
            session_id,
            verdict.clone(),
            &[],
            None,
        );
    }
    let Some(provider_ref) = reflector_provider else {
        return;
    };
    let reviewed = crate::agent::lessons::feedback_store::run_feedback_reviewer(
        sessions,
        session_id,
        &verdict,
        history,
        crate::agent::lessons::feedback_config::FeedbackReflectionMode::Auto,
        Some(Arc::clone(provider_ref)),
        true,
    )
    .await;
    if let Some((judged, items, tokens)) = reviewed
        && let Ok(guard) = store.lock()
    {
        let _ = crate::agent::lessons::feedback_store::store_feedback_items(
            &guard, session_id, cwd, &items, tokens, judged,
        );
    }
}
