//! The agent loop: stream -> tools -> feed back -> repeat.

use crate::{GuardrailDecision, Guardrails, HookNotifier, HookVerdict, SessionSink};
use futures::StreamExt;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, Usage, UsageAccounting};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, SessionId, ToolCall,
};
use std::sync::Arc;

/// Runtime knobs for one agent instance.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// System prompt prefix.
    pub system: String,
    /// Reasoning effort sent to the provider (`max` by default).
    pub reasoning_effort: String,
    /// Guardrail policy.
    pub guardrails: Guardrails,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system: "You are PrimeCortex, a fast Rust agent that learns. Use tools when they help; verify with real output.".to_owned(),
            reasoning_effort: "max".to_owned(),
            guardrails: Guardrails::default(),
        }
    }
}

/// Human approval callback: returns true to allow a gated tool call.
pub type Approver = Arc<dyn Fn(&str, &serde_json::Value) -> bool + Send + Sync>;

/// Result of one user turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Full assistant text produced this turn.
    pub text: String,
    /// Tool calls executed this turn (names, in order).
    pub tools_run: Vec<String>,
    /// Model/tool rounds consumed.
    pub steps: usize,
    /// Whether the turn ended because the model stopped cleanly.
    pub finished_cleanly: bool,
    /// Token usage reported by the provider during this turn (summed
    /// across model rounds; zero when the provider reports none).
    pub usage: Usage,
}

/// The PrimeCortex agent loop.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    approver: Option<Approver>,
    sink: Option<Arc<dyn SessionSink>>,
    hooks: HookNotifier,
    cfg: AgentConfig,
}

impl Agent {
    /// Build an agent from provider + registry (approver optional).
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        Self {
            provider,
            tools,
            approver: None,
            sink: None,
            hooks: HookNotifier::noop(),
            cfg,
        }
    }

    /// Attach an optional persistence hook, called after every turn with
    /// the full history. Without one, behavior is unchanged.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn SessionSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Attach a human-approval callback for gated tools.
    #[must_use]
    pub fn with_approver(mut self, approver: Approver) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Attach a security hook pipeline (see `hooks`). Without one, the
    /// loop runs the default no-op pipeline — except that tool outputs
    /// are still redacted (always-on, fail-closed).
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn crate::HookPipeline>) -> Self {
        self.hooks = HookNotifier::new(hooks);
        self
    }

    /// Run one user turn against `history` (mutated in place with the new
    /// user message, assistant replies and tool results).
    pub async fn run_turn(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
    ) -> Result<TurnOutcome> {
        history.push(Message::user(user_text));
        self.hooks.session_start(&ctx.session_id);
        let mut all_text = String::new();
        let mut tools_run: Vec<String> = Vec::new();
        let mut last_call_sig: Option<(String, String)> = None;
        let mut repeats = 0usize;
        let mut usage = UsageAccounting::new();

        for step in 0..self.cfg.guardrails.max_steps {
            // Optional hook-driven compaction before each model call.
            if let Some(target) = self.hooks.pre_compact(history.len()) {
                let before = history.len();
                let compacted = crate::compaction::compact(std::mem::take(history), target);
                *history = compacted;
                self.hooks.post_compact(before, history.len());
            }
            if let HookVerdict::Block { reason } = self.hooks.pre_model_call(step, history.len()) {
                let err = PrimeCortexError::PermissionDenied(format!(
                    "model call blocked by hook: {reason}"
                ));
                self.hooks.on_error(&err);
                return Err(err);
            }
            let req = CompletionRequest {
                system: self.cfg.system.clone(),
                messages: history.clone(),
                tools: self.tools.definitions(),
                reasoning_effort: self.cfg.reasoning_effort.clone(),
                max_tokens: None,
            };
            let mut stream = match self.provider.stream(req).await {
                Ok(s) => s,
                Err(e) => {
                    self.hooks.on_error(&e);
                    return Err(e);
                }
            };
            let mut turn_text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finish_reason = String::new();
            while let Some(event) = stream.next().await {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => {
                        self.hooks.on_error(&e);
                        return Err(e);
                    }
                };
                usage.observe(&event);
                match event {
                    ProviderEvent::TextDelta(t) => turn_text.push_str(&t),
                    ProviderEvent::ThinkingDelta(_) => {}
                    ProviderEvent::ToolCall(c) => {
                        calls.push(ToolCall {
                            id: c.id,
                            name: c.name,
                            arguments: c.arguments,
                        });
                    }
                    ProviderEvent::Done {
                        finish_reason: fr, ..
                    } => finish_reason = fr,
                }
            }

            // Model call finished: hand over to hooks before any tool runs.
            self.hooks
                .post_model_call(step, turn_text.len(), calls.len(), &finish_reason);

            let mut assistant_parts: Vec<ContentPart> = Vec::new();
            if !turn_text.is_empty() {
                assistant_parts.push(ContentPart::Text {
                    text: turn_text.clone(),
                });
            }
            for c in &calls {
                assistant_parts.push(ContentPart::ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                });
            }
            if !assistant_parts.is_empty() {
                history.push(Message {
                    role: Role::Assistant,
                    content: assistant_parts,
                });
            }
            all_text.push_str(&turn_text);

            if calls.is_empty() {
                let steps = step + 1;
                self.notify_sink(history, ctx, steps)?;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps,
                    finished_cleanly: finish_reason == "stop" || finish_reason.is_empty(),
                    usage: usage.usage(),
                });
            }

            let defs = self.tools.definitions();
            for call in &calls {
                let sig = (call.name.clone(), call.arguments.to_string());
                if last_call_sig.as_ref() == Some(&sig) {
                    repeats += 1;
                } else {
                    repeats = 0;
                    last_call_sig = Some(sig);
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let def_for_hook = def.as_ref().map(|d| d.name.as_str());
                // Hook verdicts compose with guardrails: a hook Block wins
                // over everything; RequireApproval forces the human path.
                let hook_verdict = self.hooks.pre_tool_use(call, def_for_hook, &ctx.session_id);
                let mut decision = match &def {
                    Some(d) => self.cfg.guardrails.decide(d, step, repeats),
                    None => GuardrailDecision::Deny,
                };
                let mut hook_block_reason: Option<String> = None;
                match hook_verdict {
                    HookVerdict::Block { reason } => {
                        hook_block_reason = Some(reason);
                        decision = GuardrailDecision::Deny;
                    }
                    HookVerdict::RequireApproval if decision == GuardrailDecision::Allow => {
                        decision = GuardrailDecision::NeedsApproval;
                    }
                    _ => {}
                }
                let output = match (&decision, &hook_block_reason) {
                    (_, Some(reason)) => primecortex_types::ToolOutput::error(format!(
                        "tool {} blocked by hook: {reason}",
                        call.name
                    )),
                    (GuardrailDecision::Allow, _) => match self.tools.dispatch(ctx, call).await {
                        Ok(o) => o,
                        Err(PrimeCortexError::NotFound(m)) => {
                            primecortex_types::ToolOutput::error(m)
                        }
                        Err(e) => primecortex_types::ToolOutput::error(e.to_string()),
                    },
                    (GuardrailDecision::NeedsApproval, _) => {
                        let approved = self
                            .approver
                            .as_ref()
                            .map(|a| a(&call.name, &call.arguments))
                            .unwrap_or(false);
                        if approved {
                            self.tools.dispatch(ctx, call).await.unwrap_or_else(|e| {
                                primecortex_types::ToolOutput::error(e.to_string())
                            })
                        } else {
                            primecortex_types::ToolOutput::error(format!(
                                "tool {} was not approved by the user",
                                call.name
                            ))
                        }
                    }
                    (GuardrailDecision::Deny, _) => primecortex_types::ToolOutput::error(format!(
                        "tool {} denied by guardrails (step budget or repeat limit)",
                        call.name
                    )),
                };
                tools_run.push(call.name.clone());
                // PostToolUse hooks may replace the content; secrets are
                // redacted regardless (fail-closed default in the notifier).
                let final_content =
                    self.hooks
                        .post_tool_use(call, &output.content.clone(), output.is_error);
                history.push(Message {
                    role: Role::Tool,
                    content: vec![ContentPart::ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: final_content,
                        is_error: output.is_error,
                    }],
                });
            }
        }

        let steps = self.cfg.guardrails.max_steps;
        self.notify_sink(history, ctx, steps)?;
        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps,
            finished_cleanly: false,
            usage: usage.usage(),
        })
    }

    fn notify_sink(&self, history: &[Message], ctx: &ToolContext, steps: usize) -> Result<()> {
        let session_id = ctx
            .session_id
            .parse::<SessionId>()
            .unwrap_or_else(|_| SessionId::default());
        if let Some(sink) = &self.sink {
            sink.on_turn(session_id, history, steps)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookPipeline;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;
    use std::sync::Mutex;

    fn registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        Arc::new(r)
    }

    #[tokio::test]
    async fn text_turn_completes() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "done");
        assert!(out.finished_cleanly);
        assert_eq!(history.len(), 2);
        // FakeProvider reports 1/1 tokens on Done.
        assert_eq!(out.usage.prompt_tokens, 1);
        assert_eq!(out.usage.completion_tokens, 1);
    }

    #[tokio::test]
    async fn sink_receives_finished_turn() {
        use crate::sink::SessionSink;
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingSink(Mutex<Vec<(primecortex_types::SessionId, Vec<Message>, usize)>>);

        impl SessionSink for RecordingSink {
            fn on_turn(
                &self,
                sid: primecortex_types::SessionId,
                history: &[Message],
                steps: usize,
            ) -> Result<()> {
                self.0
                    .lock()
                    .expect("lock")
                    .push((sid, history.to_vec(), steps));
                Ok(())
            }
        }

        let sink = Arc::new(RecordingSink::default());
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_sink(sink.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: uuid::Uuid::new_v4().to_string(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let calls = sink.0.lock().expect("lock");
        assert_eq!(calls.len(), 1, "sink called once per finished turn");
        assert_eq!(calls[0].1, history);
        assert_eq!(calls[0].2, 1);
    }

    #[tokio::test]
    async fn store_sink_persists_turn_and_resumes() {
        let store = Arc::new(crate::SessionStore::in_memory().expect("store"));
        let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
        let sink = Arc::new(crate::StoreSink::new(Arc::clone(&store), session.clone()));
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("persisted")),
            registry(),
            AgentConfig::default(),
        )
        .with_sink(sink);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: session.id.to_string(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "save me", &ctx)
            .await
            .expect("turn");
        let (loaded, back) = store.resume(session.id).expect("resume");
        assert_eq!(loaded.id, session.id);
        assert_eq!(back, history);
    }

    // --- hook pipeline integration (fake provider, synthetic tools) ---

    fn tool_agent(hooks: Arc<dyn HookPipeline>) -> Agent {
        let mut fake = FakeProvider::text_only("done");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({ "path": "note.txt" }),
        }];
        Agent::new(Arc::new(fake), Arc::new(reg), AgentConfig::default()).with_hooks(hooks)
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-hooks-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.canonicalize().expect("canonical")
    }

    struct BlockRead;
    impl HookPipeline for BlockRead {
        fn pre_tool_use(
            &self,
            call: &ToolCall,
            _def_name: Option<&str>,
            _session_id: &str,
        ) -> HookVerdict {
            if call.name == "fs.read" {
                HookVerdict::Block {
                    reason: "reads are off in this test".into(),
                }
            } else {
                HookVerdict::Allow
            }
        }
    }

    #[tokio::test]
    async fn hook_block_prevents_tool_from_running() {
        let dir = temp_dir("block");
        std::fs::write(dir.join("note.txt"), "secret file body").expect("fixture");
        let agent = tool_agent(Arc::new(BlockRead));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-block".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert!(out.tools_run.iter().any(|t| t == "fs.read"));
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(joined.contains("blocked by hook"), "{joined}");
        assert!(!joined.contains("secret file body"), "{joined}");
    }

    struct ForceApproval;
    impl HookPipeline for ForceApproval {
        fn pre_tool_use(
            &self,
            _call: &ToolCall,
            _def_name: Option<&str>,
            _session_id: &str,
        ) -> HookVerdict {
            HookVerdict::RequireApproval
        }
    }

    #[tokio::test]
    async fn hook_require_approval_forces_human_gate() {
        let dir = temp_dir("approval");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        // No approver attached: fail-closed deny despite guardrail Allow.
        let agent = tool_agent(Arc::new(ForceApproval));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-approval".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(joined.contains("was not approved"), "{joined}");
    }

    #[tokio::test]
    async fn tool_output_secrets_are_redacted_before_history() {
        let dir = temp_dir("redact");
        std::fs::write(dir.join("note.txt"), "api_key=fakevalue123456 end").expect("fixture");
        // Default no-op hooks: redaction is still always on.
        let agent = tool_agent(Arc::new(crate::NoopHooks));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-redact".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(!joined.contains("fakevalue123456"), "{joined}");
        assert!(joined.contains("[REDACTED]"), "{joined}");
    }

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
        fn post_model_call(&self, step: usize, _t: usize, tc: usize, _f: &str) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("post-model:{step}:{tc}"));
        }
        fn post_compact(&self, before: usize, after: usize) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("compact:{before}->{after}"));
        }
    }
    struct CompactOnce;
    impl HookPipeline for CompactOnce {
        fn pre_compact(&self, message_count: usize) -> Option<usize> {
            if message_count > 4 { Some(4) } else { None }
        }
    }

    #[tokio::test]
    async fn hooks_observe_turn_and_compaction_fires() {
        let rec = Arc::new(Recorder::default());
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(rec.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-obs".into(),
        };
        let mut history: Vec<Message> = (0..8).map(|i| Message::user(format!("m{i}"))).collect();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        {
            let events = rec.events.lock().expect("lock");
            assert!(events.iter().any(|e| e == "session:s-obs"), "{events:?}");
            assert!(
                events.iter().any(|e| e.starts_with("post-model:")),
                "{events:?}"
            );
        }

        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("hi")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(Arc::new(CompactOnce));
        let mut history: Vec<Message> = (0..10).map(|i| Message::user(format!("m{i}"))).collect();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert!(history.len() <= 6, "compacted history: {}", history.len());
    }

    struct BlockModel;
    impl HookPipeline for BlockModel {
        fn pre_model_call(&self, _step: usize, _message_count: usize) -> HookVerdict {
            HookVerdict::Block {
                reason: "no models in this test".into(),
            }
        }
    }

    #[tokio::test]
    async fn hook_block_on_model_call_aborts_turn() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("never")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(Arc::new(BlockModel));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-blockmodel".into(),
        };
        let mut history = Vec::new();
        let err = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect_err("blocked");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{err:?}"
        );
    }
}
