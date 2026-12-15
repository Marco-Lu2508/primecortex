//! Agent tests: keepalive.

use crate::Guardrails;
use crate::hooks::HookPipeline;
use async_trait::async_trait;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtins::ReadFileTool;
use std::sync::Mutex;

use super::super::*;

use super::super::{
    dynamic_context::*, guards::*, learning::*, lessons::inject::*, lessons::signatures::*,
    lessons::subtraj::*, outcome::*,
};
use super::common::*;

/// Counting provider for the keepalive seam: step 1 emits a slow
/// `stub.read` tool call, later real steps answer text; every real
/// step reports cache usage (read 800 / creation 50, uncached 100).
/// A keepalive request is recognized by its 1-token cap and
/// answered with a bare Done (its usage must stay uncounted).
pub(super) struct CacheCountingProvider {
    pub(super) calls: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) keepalives: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) real_calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Provider for CacheCountingProvider {
    fn slug(&self) -> &str {
        "cache-counting"
    }
    fn default_model(&self) -> &str {
        "cache-counting-model"
    }
    fn prompt_cache_enabled(&self) -> bool {
        true
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let done = |finish: &str| {
            Ok(ProviderEvent::Done {
                finish_reason: finish.to_owned(),
                prompt_tokens: Some(100),
                completion_tokens: Some(1),
            })
        };
        if req.max_tokens == Some(1) {
            self.keepalives.fetch_add(1, Ordering::SeqCst);
            return Ok(Box::pin(futures::stream::iter(vec![done("stop")])));
        }
        let seq = self.real_calls.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if seq == 0 {
            events.push(Ok(ProviderEvent::ToolCall(
                primecortex_provider::ToolCallRequest {
                    id: "c1".to_owned(),
                    name: "stub.read".to_owned(),
                    arguments: serde_json::json!({"tag": "slow", "sleep_ms": 50}),
                },
            )));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
        }
        events.push(Ok(ProviderEvent::CacheUsage {
            cache_read_input_tokens: Some(800),
            cache_creation_input_tokens: Some(50),
        }));
        events.push(done(if seq == 0 { "tool_calls" } else { "stop" }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) struct StepFactsRecorder {
    pub(super) steps: Arc<Mutex<Vec<ModelStepFacts>>>,
}

impl TurnObserver for StepFactsRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
    fn on_model_step_finished(&self, facts: &ModelStepFacts) {
        self.steps.lock().expect("steps lock").push(facts.clone());
    }
}

pub(super) struct CacheCountingRig {
    pub(super) agent: Agent,
    pub(super) calls: SharedCount,
    pub(super) keepalives: SharedCount,
    pub(super) steps: Arc<Mutex<Vec<ModelStepFacts>>>,
}

pub(super) fn cache_counting_agent(keepalive_enabled: bool) -> CacheCountingRig {
    let calls: SharedCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let keepalives: SharedCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let provider = CacheCountingProvider {
        calls: Arc::clone(&calls),
        keepalives: Arc::clone(&keepalives),
        real_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SleepyReadTool {
        log: Arc::new(Mutex::new(Vec::new())),
        inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        max_inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        cancel_token: None,
        cancel_after_ms: 0,
    }));
    let steps = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default())
        .with_cache_keepalive(keepalive_enabled, std::time::Duration::from_millis(10))
        .with_observer(Arc::new(StepFactsRecorder {
            steps: Arc::clone(&steps),
        }));
    CacheCountingRig {
        agent,
        calls,
        keepalives,
        steps,
    }
}

#[test]
fn cache_keepalive_env_and_due_seams() {
    assert!(!cache_keepalive_enabled_from(None));
    assert!(!cache_keepalive_enabled_from(Some("0")));
    assert!(!cache_keepalive_enabled_from(Some("true")));
    assert!(!cache_keepalive_enabled_from(Some("")));
    assert!(cache_keepalive_enabled_from(Some("1")));
    assert!(cache_keepalive_enabled_from(Some(" 1 ")));

    let threshold = std::time::Duration::from_secs(240);
    let long = std::time::Duration::from_secs(300);
    let short = std::time::Duration::from_secs(10);
    // Enabled + cache breakpoints + long gap: due.
    assert!(cache_keepalive_due(true, true, long, threshold));
    assert!(cache_keepalive_due(true, true, threshold, threshold));
    // Env opt-out or provider without TTL breakpoints: never due.
    assert!(!cache_keepalive_due(false, true, long, threshold));
    assert!(!cache_keepalive_due(true, false, long, threshold));
    assert!(!cache_keepalive_due(false, false, long, threshold));
    // Short gap (the normal case): no paid keepalive.
    assert!(!cache_keepalive_due(true, true, short, threshold));
    assert_eq!(CACHE_KEEPALIVE_THRESHOLD, threshold);
}

#[tokio::test]
async fn cache_keepalive_fires_once_after_long_tool_when_enabled() {
    use std::sync::atomic::Ordering;
    let rig = cache_counting_agent(true);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = rig
        .agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "turn completes: {out:?}");
    // 2 real model steps + exactly 1 keepalive before step 2
    // (the 50 ms stub tool crossed the 10 ms test threshold).
    assert_eq!(rig.keepalives.load(Ordering::SeqCst), 1);
    assert_eq!(rig.calls.load(Ordering::SeqCst), 3);
    // Cache accounting rides the real steps only: the keepalive's
    // bare Done (prompt 100) is maintenance, not folded in.
    assert_eq!(out.usage.prompt_tokens, 200);
    assert_eq!(out.usage.cache_read_input_tokens, 1600);
    assert_eq!(out.usage.cache_creation_input_tokens, 100);
    assert_eq!(out.usage.cache_turns_reported, 2);
    let rate = out.usage.cache_rate().expect("cache data present");
    assert!((rate - 1600.0 / 1900.0).abs() < 1e-12, "rate {rate}");
    // Both steps surface their cache read on the trace facts.
    let steps = rig.steps.lock().expect("steps lock");
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[0].cache_read_tokens, Some(800));
    assert_eq!(steps[1].cache_read_tokens, Some(800));
    // Additive pc28: the creation count rides the same event.
    assert_eq!(steps[0].cache_creation_tokens, Some(50), "{steps:?}");
    assert_eq!(steps[1].cache_creation_tokens, Some(50), "{steps:?}");
}

#[tokio::test]
async fn cache_keepalive_sends_nothing_when_disabled() {
    use std::sync::atomic::Ordering;
    let rig = cache_counting_agent(false);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = rig
        .agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "turn completes: {out:?}");
    // Same long tool, keepalive off (the default): zero extra
    // provider calls — exactly the 2 real model steps.
    assert_eq!(rig.keepalives.load(Ordering::SeqCst), 0);
    assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    // Cache accounting itself is independent of the keepalive.
    assert_eq!(out.usage.cache_read_input_tokens, 1600);
}
