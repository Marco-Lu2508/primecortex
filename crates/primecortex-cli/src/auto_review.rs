//! Conservative auto-review approver (T17A-9): a bounded
//! [`AsyncApprover`] wrapper that may auto-allow ONLY
//! non-mutating tools, and escalates everything else to the
//! wrapped fallback approver (human prompt / deny-all / web hub).
//!
//! Escalation invariants (the reason this wrapper exists):
//! - The core approver trait carries only `(tool, arguments)`,
//!   never the [`ToolDefinition`]; this wrapper therefore looks
//!   the definition up in the same [`ToolRegistry`] the agent
//!   dispatches through. Unknown tool or `mutates == true`
//!   escalates WITHOUT a model call.
//! - A model `allow` verdict is honoured only for a confirmed
//!   `mutates == false` definition.
//! - Provider errors, timeouts ([`AUTO_REVIEW_TIMEOUT`]),
//!   unparseable verdicts and model `deny` verdicts all escalate
//!   to the fallback — the wrapper never invents a denial of its
//!   own beyond what the fallback decides, and never allows on
//!   a guess.
//!
//! Opt-in only: `--auto-review` or `PRIMECORTEX_AUTO_REVIEW=1`.

use async_trait::async_trait;
use futures::StreamExt as _;
use primecortex_core::{AsyncApprover, SharedAsyncApprover};
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolRegistry;
use primecortex_types::Message;
use std::sync::Arc;
use std::time::Duration;

/// Hard timeout for one reviewer verdict call.
pub const AUTO_REVIEW_TIMEOUT: Duration = Duration::from_secs(10);

/// Reviewer system prompt (single const block with the schema
/// below, so the contract reviewed here is the contract sent).
pub const AUTO_REVIEW_SYSTEM_PROMPT: &str = "You are a conservative approval reviewer for one tool call. \
Reply with strict JSON only: {\"decision\": \"allow\"} or {\"decision\": \"deny\"}. \
Allow only when the exact call is clearly safe and read-only in effect. \
When in doubt, deny.";

/// Strict verdict schema sent as `response_format`.
pub fn auto_review_response_format() -> serde_json::Value {
    serde_json::json!({
        "type": "json_schema",
        "json_schema": {
            "name": "auto_review_verdict",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "decision": {"type": "string", "enum": ["allow", "deny"]}
                },
                "required": ["decision"],
                "additionalProperties": false
            }
        }
    })
}

/// Parse one reviewer reply: `Some(true)` = allow,
/// `Some(false)` = deny, `None` = garbage (caller escalates).
/// A surrounding markdown fence is tolerated, nothing else.
#[must_use]
pub fn parse_auto_review_verdict(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    let json_slice = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    let parsed: serde_json::Value = serde_json::from_str(json_slice).ok()?;
    match parsed.get("decision")?.as_str()? {
        "allow" => Some(true),
        "deny" => Some(false),
        _ => None,
    }
}

/// Whether auto-review is enabled: explicit flag, or
/// `PRIMECORTEX_AUTO_REVIEW=1` in the environment.
#[must_use]
pub fn auto_review_enabled(flag: bool) -> bool {
    auto_review_enabled_with(
        flag,
        std::env::var("PRIMECORTEX_AUTO_REVIEW").ok().as_deref(),
    )
}

/// [`auto_review_enabled`] with the env value supplied (tests).
#[must_use]
pub fn auto_review_enabled_with(flag: bool, env_value: Option<&str>) -> bool {
    flag || env_value == Some("1")
}

/// Approver adapter over the synchronous [`Approver`] closure
/// type, for use as an auto-review fallback. The sync closure
/// runs on a blocking thread; a panicked/closed join reads as
/// deny (fail-closed).
pub struct SyncApproverAdapter(pub primecortex_core::agent::Approver);

#[async_trait]
impl AsyncApprover for SyncApproverAdapter {
    async fn approve(&self, _session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        let approver = Arc::clone(&self.0);
        let tool = tool.to_owned();
        let arguments = arguments.clone();
        matches!(
            tokio::task::spawn_blocking(move || approver(&tool, &arguments)).await,
            Ok(true)
        )
    }
}

/// Conservative auto-review wrapper (see module docs).
pub struct AutoReviewApprover {
    reviewer: Arc<dyn Provider>,
    fallback: SharedAsyncApprover,
    registry: Arc<ToolRegistry>,
    timeout: Duration,
}

impl AutoReviewApprover {
    /// Wrap `fallback` with reviewer-provider auto-approval for
    /// confirmed non-mutating tools only.
    #[must_use]
    pub fn new(
        reviewer: Arc<dyn Provider>,
        fallback: SharedAsyncApprover,
        registry: Arc<ToolRegistry>,
    ) -> Self {
        Self {
            reviewer,
            fallback,
            registry,
            timeout: AUTO_REVIEW_TIMEOUT,
        }
    }

    /// Override the verdict timeout (tests use short values).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Ask the reviewer provider for one verdict; `None` on any
    /// provider error or unparseable reply (caller escalates).
    async fn reviewer_verdict(&self, tool: &str, arguments: &serde_json::Value) -> Option<bool> {
        let req = CompletionRequest {
            system: AUTO_REVIEW_SYSTEM_PROMPT.to_owned(),
            messages: vec![Message::user(format!(
                "Tool: {tool}\nArguments: {arguments}"
            ))],
            tools: Vec::new(),
            reasoning_effort: "low".to_owned(),
            max_tokens: Some(64),
            response_format: Some(auto_review_response_format()),
        };
        let mut stream = self.reviewer.stream(req).await.ok()?;
        let mut raw = String::new();
        while let Some(event) = stream.next().await {
            match event {
                Ok(ProviderEvent::TextDelta(text)) => raw.push_str(&text),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        parse_auto_review_verdict(&raw)
    }
}

#[async_trait]
impl AsyncApprover for AutoReviewApprover {
    async fn approve(&self, session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        // Only a confirmed non-mutating definition may ever be
        // auto-allowed; everything else escalates immediately.
        let non_mutating = self
            .registry
            .get(tool)
            .is_some_and(|t| !t.definition().mutates);
        if !non_mutating {
            return self.fallback.approve(session_id, tool, arguments).await;
        }
        let verdict =
            tokio::time::timeout(self.timeout, self.reviewer_verdict(tool, arguments)).await;
        match verdict {
            // Model allow on a confirmed read-only tool: the one
            // path where this wrapper answers `true` itself.
            Ok(Some(true)) => true,
            // Deny verdict, provider error, timeout, garbage:
            // escalate to the fallback approver.
            _ => self.fallback.approve(session_id, tool, arguments).await,
        }
    }

    /// Delegate saved approvals to the fallback (e.g. the web
    /// hub); the reviewer model never saves rules itself.
    fn remember_approval(&self, tool: &str, arguments: &serde_json::Value) {
        self.fallback.remember_approval(tool, arguments);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::{Tool, ToolContext};
    use primecortex_types::{PrimeCortexError, Result as PcResult, ToolDefinition, ToolOutput};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Synthetic tool with a fixed mutates flag.
    struct NamedTool {
        name: &'static str,
        mutates: bool,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_owned(),
                description: "synthetic".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
                requires_approval: true,
                mutates: self.mutates,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> PcResult<ToolOutput> {
            Ok(ToolOutput::ok(serde_json::json!({})))
        }
    }

    fn registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(NamedTool {
            name: "fs.read",
            mutates: false,
        }));
        reg.register(Arc::new(NamedTool {
            name: "fs.write",
            mutates: true,
        }));
        Arc::new(reg)
    }

    /// Fallback approver counting escalations.
    struct CountingFallback {
        calls: Arc<AtomicUsize>,
        verdict: bool,
    }

    #[async_trait]
    impl AsyncApprover for CountingFallback {
        async fn approve(
            &self,
            _session_id: &str,
            _tool: &str,
            _arguments: &serde_json::Value,
        ) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.verdict
        }
    }

    /// Provider whose stream open always fails.
    struct ErrorProvider;

    #[async_trait]
    impl Provider for ErrorProvider {
        fn slug(&self) -> &str {
            "error-test"
        }
        fn default_model(&self) -> &str {
            "error-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn futures::Stream<Item = PcResult<ProviderEvent>> + Send>>>
        {
            Err(PrimeCortexError::Tool("reviewer down".into()))
        }
    }

    /// Provider that never answers (pending stream).
    struct HangProvider;

    #[async_trait]
    impl Provider for HangProvider {
        fn slug(&self) -> &str {
            "hang-test"
        }
        fn default_model(&self) -> &str {
            "hang-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn futures::Stream<Item = PcResult<ProviderEvent>> + Send>>>
        {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    fn make_approver(
        reviewer: Arc<dyn Provider>,
        fallback_verdict: bool,
    ) -> (AutoReviewApprover, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let fallback: SharedAsyncApprover = Arc::new(CountingFallback {
            calls: Arc::clone(&calls),
            verdict: fallback_verdict,
        });
        (
            AutoReviewApprover::new(reviewer, fallback, registry()),
            calls,
        )
    }

    #[test]
    fn verdict_parsing_and_env_gate() {
        assert_eq!(
            parse_auto_review_verdict("{\"decision\":\"allow\"}"),
            Some(true)
        );
        assert_eq!(
            parse_auto_review_verdict("{\"decision\":\"deny\"}"),
            Some(false)
        );
        assert_eq!(
            parse_auto_review_verdict("```json\n{\"decision\":\"allow\"}\n```"),
            Some(true)
        );
        assert_eq!(parse_auto_review_verdict("not json"), None);
        assert_eq!(parse_auto_review_verdict("{\"decision\":\"maybe\"}"), None);
        assert_eq!(parse_auto_review_verdict("{}"), None);
        assert!(auto_review_enabled_with(true, None));
        assert!(auto_review_enabled_with(false, Some("1")));
        assert!(!auto_review_enabled_with(false, Some("0")));
        assert!(!auto_review_enabled_with(false, None));
    }

    #[tokio::test]
    async fn allow_verdict_on_readonly_tool_skips_fallback() {
        let reviewer: Arc<dyn Provider> =
            Arc::new(FakeProvider::text_only("{\"decision\":\"allow\"}"));
        let (ar, calls) = make_approver(reviewer, false);
        let args = serde_json::json!({"path": "a.txt"});
        assert!(ar.approve("s1", "fs.read", &args).await);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "fallback must not be asked"
        );
    }

    #[tokio::test]
    async fn allow_attempt_on_mutating_tool_escalates_without_model_allow() {
        // Security proof (T17A-9): even a reviewer "allow" can
        // never auto-approve a mutating tool — the fallback
        // decides. Fallback says no here, so the call is denied.
        let reviewer: Arc<dyn Provider> =
            Arc::new(FakeProvider::text_only("{\"decision\":\"allow\"}"));
        let (ar, calls) = make_approver(reviewer, false);
        let args = serde_json::json!({"path": "a.txt"});
        assert!(!ar.approve("s1", "fs.write", &args).await);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "mutating tool must escalate"
        );
    }

    #[tokio::test]
    async fn garbage_and_error_and_timeout_all_escalate() {
        let args = serde_json::json!({"path": "a.txt"});
        // Garbage verdict.
        let reviewer: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("sure, looks fine"));
        let (ar, calls) = make_approver(reviewer, true);
        assert!(
            ar.approve("s1", "fs.read", &args).await,
            "fallback verdict stands"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Provider error.
        let (ar, calls) = make_approver(Arc::new(ErrorProvider), true);
        assert!(ar.approve("s1", "fs.read", &args).await);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Timeout (short test timeout against a hanging provider).
        let reviewer: Arc<dyn Provider> = Arc::new(HangProvider);
        let (ar, calls) = make_approver(reviewer, true);
        let ar = ar.with_timeout(Duration::from_millis(50));
        assert!(ar.approve("s1", "fs.read", &args).await);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Unknown tool: escalates without trusting the model.
        let reviewer: Arc<dyn Provider> =
            Arc::new(FakeProvider::text_only("{\"decision\":\"allow\"}"));
        let (ar, calls) = make_approver(reviewer, false);
        assert!(!ar.approve("s1", "no.such.tool", &args).await);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn deny_verdict_escalates_to_fallback() {
        let reviewer: Arc<dyn Provider> =
            Arc::new(FakeProvider::text_only("{\"decision\":\"deny\"}"));
        let (ar, calls) = make_approver(reviewer, true);
        let args = serde_json::json!({"path": "a.txt"});
        // Reviewer deny does not silently deny either: the
        // fallback (human) has the last word.
        assert!(ar.approve("s1", "fs.read", &args).await);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
