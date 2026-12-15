//! Security hook pipeline (Blueprint §2.6, §2.9).
//!
//! Enforcement points around the loop: `SessionStart`, `PreModelCall` /
//! `PostModelCall`, `PreToolUse` / `PostToolUse`, `PreCompact` /
//! `PostCompact`, and `OnError`. Hooks are plain synchronous traits: they
//! observe and decide, they never do I/O on the hot path (a hook that
//! needs I/O can block briefly or hand off via a channel — turning this
//! trait async is a deliberate, reviewed change, not an accident).
//!
//! Semantics (enforced by the loop in `agent`):
//! - `PreModelCall` returning `Block` aborts the turn with
//!   `PermissionDenied` (the user message is already in history — callers
//!   that pre-validate should use their own gate before calling).
//! - `PreToolUse` returning `Block` means the tool never runs; the model
//!   receives an error tool-result saying so. `RequireApproval` forces
//!   the human-approval path even for tools not marked approval-gated.
//! - `PostToolUse` may return replacement output content; the loop then
//!   redacts secrets from whatever content results (see [`crate::redact`])
//!   before it enters history or any sink. Redaction is always on.
//! - `PreCompact` returning `Some(target)` compacts history to roughly
//!   `target` messages before the next model call.
//! - `OnError` fires for provider/stream failures and hook blocks,
//!   before the error propagates to the caller.
//!
//! The default ([`NoopHooks`]) allows everything and observes nothing.

use primecortex_types::{PrimeCortexError, ToolCall};
use serde_json::Value;
use std::sync::Arc;

/// Decision a hook returns from a pre-event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookVerdict {
    /// Proceed as guardrails/config dictate.
    Allow,
    /// Force the human-approval path for this call.
    RequireApproval,
    /// Refuse; the operation never happens.
    Block {
        /// Human-readable reason fed back to the model/caller.
        reason: String,
    },
}

/// The hook surface. Every method defaults to the permissive no-op, so
/// implementations override only the events they care about.
pub trait HookPipeline: Send + Sync {
    /// Fired once at the start of a turn.
    fn session_start(&self, _session_id: &str) {}

    /// Fired before every model call (`step` is 0-based, `message_count`
    /// is the current history length including the new user message).
    fn pre_model_call(&self, _step: usize, _message_count: usize) -> HookVerdict {
        HookVerdict::Allow
    }

    /// Fired after a model call completes, before its tool calls run.
    fn post_model_call(
        &self,
        _step: usize,
        _text_len: usize,
        _tool_calls: usize,
        _finish_reason: &str,
    ) {
    }

    /// Fired before a tool runs. `def_name` is `None` when no registered
    /// tool matches the call (guardrails will deny it anyway).
    fn pre_tool_use(
        &self,
        _call: &ToolCall,
        _def_name: Option<&str>,
        _session_id: &str,
    ) -> HookVerdict {
        HookVerdict::Allow
    }

    /// Fired after a tool ran (or was blocked/denied). Return `Some` to
    /// replace the output content that reaches the model; `None` keeps
    /// the tool's own output. The loop redacts secrets either way.
    fn post_tool_use(
        &self,
        _call: &ToolCall,
        _output_content: &Value,
        _is_error: bool,
    ) -> Option<Value> {
        None
    }

    /// Fired before each model call; `Some(target)` compacts history to
    /// roughly `target` messages first.
    fn pre_compact(&self, _message_count: usize) -> Option<usize> {
        None
    }

    /// Fired after a compaction ran.
    fn post_compact(&self, _before: usize, _after: usize) {}

    /// Fired when the provider/stream fails or a hook blocks a model
    /// call, before the error returns to the caller.
    fn on_error(&self, _error: &PrimeCortexError) {}
}

/// The default pipeline: allows everything, observes nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHooks;

impl HookPipeline for NoopHooks {}

/// Adapter the agent loop calls: forwards to the configured pipeline and
/// applies redaction to `PostToolUse` results. Kept separate from
/// [`HookPipeline`] so the loop never imports redaction details.
pub struct HookNotifier {
    hooks: Arc<dyn HookPipeline>,
}

impl HookNotifier {
    /// Wrap a pipeline.
    #[must_use]
    pub fn new(hooks: Arc<dyn HookPipeline>) -> Self {
        Self { hooks }
    }

    /// The no-op pipeline.
    #[must_use]
    pub fn noop() -> Self {
        Self::new(Arc::new(NoopHooks))
    }

    /// Forward `session_start`.
    pub fn session_start(&self, session_id: &str) {
        self.hooks.session_start(session_id);
    }

    /// The wrapped pipeline (the Code Mode gate captures the same
    /// pipeline the turn loop runs).
    #[must_use]
    pub fn pipeline(&self) -> Arc<dyn HookPipeline> {
        Arc::clone(&self.hooks)
    }

    /// Forward `pre_model_call`.
    #[must_use]
    pub fn pre_model_call(&self, step: usize, message_count: usize) -> HookVerdict {
        self.hooks.pre_model_call(step, message_count)
    }

    /// Forward `post_model_call`.
    pub fn post_model_call(
        &self,
        step: usize,
        text_len: usize,
        tool_calls: usize,
        finish_reason: &str,
    ) {
        self.hooks
            .post_model_call(step, text_len, tool_calls, finish_reason);
    }

    /// Forward `pre_tool_use`.
    #[must_use]
    pub fn pre_tool_use(
        &self,
        call: &ToolCall,
        def_name: Option<&str>,
        session_id: &str,
    ) -> HookVerdict {
        self.hooks.pre_tool_use(call, def_name, session_id)
    }

    /// [`HookNotifier::pre_tool_use`] on a blocking thread (finding
    /// A8): configured hooks spawn shell processes and sleep-poll
    /// them, which must never occupy an async runtime worker. The
    /// call is owned (cloned) into `spawn_blocking`; a join failure
    /// fails closed (`Block`) for this pre-dispatch verdict.
    pub async fn pre_tool_use_blocking(
        &self,
        call: ToolCall,
        def_name: Option<String>,
        session_id: String,
    ) -> HookVerdict {
        self.pre_tool_use_blocking_cancellable(
            call,
            def_name,
            session_id,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    /// [`HookNotifier::pre_tool_use_blocking`] raced against the
    /// turn cancel token (CORE-5/CORE-6): cancelling the turn no
    /// longer waits for a stuck hook thread to finish its sleep-poll;
    /// cancellation fails closed (`Block`).
    pub async fn pre_tool_use_blocking_cancellable(
        &self,
        call: ToolCall,
        def_name: Option<String>,
        session_id: String,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> HookVerdict {
        let hooks = Arc::clone(&self.hooks);
        let joined = tokio::task::spawn_blocking(move || {
            hooks.pre_tool_use(&call, def_name.as_deref(), &session_id)
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => HookVerdict::Block {
                reason: "turn cancelled while pre_tool_use hook was running (fail-closed)".to_owned(),
            },
            joined = joined => match joined {
                Ok(verdict) => verdict,
                Err(e) => HookVerdict::Block {
                    reason: format!("hook pipeline join failed (fail-closed): {e}"),
                },
            },
        }
    }

    /// Forward `session_start` on a blocking thread (CORE-5):
    /// configured hooks spawn shell processes and must never run on
    /// an async runtime worker.
    pub async fn session_start_blocking(&self, session_id: String) {
        let hooks = Arc::clone(&self.hooks);
        let _ = tokio::task::spawn_blocking(move || hooks.session_start(&session_id)).await;
    }

    /// [`HookNotifier::post_tool_use`] on a blocking thread, raced
    /// against the turn cancel token (CORE-5): on cancel the tool's
    /// own (redacted) content stands — a post hook cannot veto a
    /// call that already happened.
    pub async fn post_tool_use_blocking(
        &self,
        call: ToolCall,
        content: Value,
        is_error: bool,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Value {
        let original = content.clone();
        let hooks = Arc::clone(&self.hooks);
        let joined = tokio::task::spawn_blocking(move || {
            hooks.post_tool_use(&call, &content, is_error)
        });
        let replaced = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            joined = joined => match joined {
                Ok(replaced) => replaced,
                Err(_) => None,
            },
        };
        crate::redact::redact_value(&replaced.unwrap_or(original))
    }

    /// Forward `pre_compact` on a blocking thread (CORE-5); a join
    /// failure yields `None` (no hook-driven compaction).
    pub async fn pre_compact_blocking(&self, message_count: usize) -> Option<usize> {
        let hooks = Arc::clone(&self.hooks);
        match tokio::task::spawn_blocking(move || hooks.pre_compact(message_count)).await {
            Ok(target) => target,
            Err(_) => None,
        }
    }

    /// Forward `on_error` on a blocking thread (CORE-5).
    pub async fn on_error_blocking(&self, error: &PrimeCortexError) {
        let error = error.clone();
        let hooks = Arc::clone(&self.hooks);
        let _ = tokio::task::spawn_blocking(move || hooks.on_error(&error)).await;
    }

    /// [`HookNotifier::pre_model_call`] on a blocking thread (same
    /// rationale as [`HookNotifier::pre_tool_use_blocking`]); a join
    /// failure fails closed (`Block` aborts the turn).
    pub async fn pre_model_call_blocking(&self, step: usize, message_count: usize) -> HookVerdict {
        let hooks = Arc::clone(&self.hooks);
        let joined =
            tokio::task::spawn_blocking(move || hooks.pre_model_call(step, message_count)).await;
        match joined {
            Ok(verdict) => verdict,
            Err(e) => HookVerdict::Block {
                reason: format!("hook pipeline join failed (fail-closed): {e}"),
            },
        }
    }

    /// Forward `post_tool_use`, then redact secrets from the resulting
    /// content (hook replacement or the tool's own output). This is the
    /// fail-closed default: tool outputs never enter history — or any
    /// sink, log or transcript derived from history — unredacted.
    #[must_use]
    pub fn post_tool_use(&self, call: &ToolCall, content: &Value, is_error: bool) -> Value {
        let replaced = self.hooks.post_tool_use(call, content, is_error);
        crate::redact::redact_value(&replaced.unwrap_or_else(|| content.clone()))
    }

    /// Forward `pre_compact`.
    #[must_use]
    pub fn pre_compact(&self, message_count: usize) -> Option<usize> {
        self.hooks.pre_compact(message_count)
    }

    /// Forward `post_compact`.
    pub fn post_compact(&self, before: usize, after: usize) {
        self.hooks.post_compact(before, after);
    }

    /// Forward `on_error`.
    pub fn on_error(&self, error: &PrimeCortexError) {
        self.hooks.on_error(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<String>>,
    }

    impl HookPipeline for Recorder {
        fn session_start(&self, session_id: &str) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("session:{session_id}"));
        }
        fn pre_tool_use(
            &self,
            call: &ToolCall,
            _def_name: Option<&str>,
            _session_id: &str,
        ) -> HookVerdict {
            self.events
                .lock()
                .expect("lock")
                .push(format!("pre:{}", call.name));
            HookVerdict::Allow
        }
        fn on_error(&self, error: &PrimeCortexError) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("error:{error}"));
        }
    }

    #[test]
    fn noop_defaults_allow_everything() {
        let n = HookNotifier::noop();
        assert_eq!(n.pre_model_call(0, 3), HookVerdict::Allow);
        assert_eq!(n.pre_compact(100), None);
        let call = ToolCall {
            id: "c1".into(),
            name: "t".into(),
            arguments: serde_json::json!({}),
        };
        assert_eq!(n.pre_tool_use(&call, Some("t"), "s"), HookVerdict::Allow);
        // No replacement -> original content, redacted (nothing to redact here).
        let out = n.post_tool_use(&call, &serde_json::json!({"ok": true}), false);
        assert_eq!(out, serde_json::json!({"ok": true}));
    }

    #[test]
    fn notifier_forwards_events_to_the_pipeline() {
        let rec = Arc::new(Recorder::default());
        let n = HookNotifier::new(rec.clone());
        n.session_start("sess-1");
        let call = ToolCall {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({}),
        };
        let _ = n.pre_tool_use(&call, Some("fs.read"), "sess-1");
        n.on_error(&PrimeCortexError::Provider("boom".into()));
        let events = rec.events.lock().expect("lock");
        assert_eq!(events[0], "session:sess-1");
        assert_eq!(events[1], "pre:fs.read");
        assert!(events[2].contains("boom"));
    }
}
