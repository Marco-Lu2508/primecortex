//! A10/D1 budget-default tests for the ACP builder (kept out of the
//! oversize `server.rs`).

use super::*;

fn rpc(id: u32, method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

#[tokio::test]
async fn acp_builder_applies_default_budgets_and_output_cap() {
    // A10/D1 (T40-A): an ACP server built from an uncapped config
    // must not run uncapped — the builder fills the documented
    // turn/session budget defaults and the default per-call
    // output cap (16384), matching the CLI builders (T33).
    use primecortex_provider::ProviderEvent;
    use primecortex_tools::builtins::ReadFileTool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct HeavyTool {
        seen_max: Arc<StdMutex<Vec<Option<u32>>>>,
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for HeavyTool {
        fn slug(&self) -> &str {
            "heavy-tool"
        }
        fn default_model(&self) -> &str {
            "heavy-tool-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut seen) = self.seen_max.lock() {
                seen.push(req.max_tokens);
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: serde_json::json!({"path": "loop.txt"}),
                    },
                )),
                Ok(ProviderEvent::Done {
                    finish_reason: "tool_calls".to_owned(),
                    // 1.2M reported tokens per call: the 2M
                    // default turn cap trips on the second call.
                    prompt_tokens: Some(600_000),
                    completion_tokens: Some(600_000),
                }),
            ])))
        }
    }
    let seen_max = Arc::new(StdMutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    let cfg = AgentConfig {
        budget: primecortex_core::AgentBudget::default(),
        max_output_tokens: None,
        ..AgentConfig::default()
    };
    let server = AcpServer::new(
        Arc::new(HeavyTool {
            seen_max: Arc::clone(&seen_max),
            calls: Arc::clone(&calls),
        }),
        Arc::new(reg),
        cfg,
        "/tmp",
    );
    let _ = server
        .handle(&rpc(
            1,
            "session/new",
            serde_json::json!({"sessionId": "heavy", "cwd": "/tmp"}),
        ))
        .await;
    let out = server
        .handle(&rpc(
            2,
            "session/prompt",
            serde_json::json!({"sessionId": "pc-heavy", "prompt": "loop heavy"}),
        ))
        .await;
    assert_eq!(
        out.pointer("/result/_meta/primecortex/nativeStopReason")
            .and_then(|v| v.as_str()),
        Some("budget_exhausted"),
        "default turn budget must stop the turn: {out}"
    );
    let n_calls = calls.load(Ordering::SeqCst);
    assert!(
        (1..=3).contains(&n_calls),
        "budget stop after at most 3 calls, got {n_calls}"
    );
    let seen = seen_max.lock().expect("seen lock");
    assert!(!seen.is_empty(), "provider saw at least one request");
    assert!(
        seen.iter()
            .all(|m| *m == Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)),
        "every request carries the default output cap: {seen:?}"
    );
}
