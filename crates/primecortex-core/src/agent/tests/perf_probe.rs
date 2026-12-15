//! Agent tests: per-step perf probe on a 1000-message fake session.
//!
//! The provider emits one `fs.read` tool call per round (distinct
//! paths, so the loop guard stays quiet) and the turn runs a fixed
//! number of steps. The test prints steps/s; it asserts completion,
//! not a threshold (host speed varies) — the before/after numbers
//! are compared when this probe is run around the perf change.

use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

use primecortex_tools::ToolContext;

use super::super::*;
use super::common::*;

struct PerfProvider {
    calls: AtomicUsize,
    max_steps: usize,
}

#[async_trait]
impl Provider for PerfProvider {
    fn slug(&self) -> &str {
        "perf-probe"
    }
    fn default_model(&self) -> &str {
        "perf-probe-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if n + 1 >= self.max_steps {
            events.push(Ok(ProviderEvent::TextDelta("perf done".to_owned())));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        } else {
            events.push(Ok(ProviderEvent::ToolCall(call_req(
                &format!("perf-{n}"),
                "fs.read",
                serde_json::json!({ "path": format!("perf-probe-{n}.txt") }),
            ))));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "tool_calls".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[tokio::test]
async fn perf_probe_1000_message_session_steps_per_second() {
    const STEPS: usize = 24;
    let filler = "wort ".repeat(80); // ~400 chars per message
    let mut history: Vec<Message> = Vec::with_capacity(1000);
    history.push(Message::system("Du bist PrimeCortex."));
    for i in 0..500 {
        history.push(Message::user(format!("turn {i} {filler}")));
        history.push(Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: format!("antwort {i} {filler}"),
            }],
        });
    }
    assert_eq!(history.len(), 1001);
    let mut cfg = AgentConfig::default();
    cfg.guardrails.max_steps = STEPS;
    let agent = Agent::new(
        Arc::new(PerfProvider {
            calls: AtomicUsize::new(0),
            max_steps: STEPS,
        }),
        registry(),
        cfg,
    );
    let ws = temp_dir("perf-probe");
    for n in 0..STEPS {
        std::fs::write(
            ws.join(format!("perf-probe-{n}.txt")),
            format!("probe body {n}"),
        )
        .expect("seed probe file");
    }
    let cwd = ws.to_string_lossy().into_owned();
    let ctx = ToolContext {
        cwd,
        session_id: "s-perf".into(),
    };
    let started = std::time::Instant::now();
    let out = agent
        .run_turn(&mut history, "perf probe turn", &ctx)
        .await
        .expect("turn");
    let elapsed = started.elapsed();
    let steps = out.steps as f64;
    eprintln!(
        "PERF-PROBE steps={} elapsed_ms={} steps_per_s={:.1}",
        out.steps,
        elapsed.as_millis(),
        steps / elapsed.as_secs_f64()
    );
    assert_eq!(out.text, "perf done");
    assert!(out.finished_cleanly, "{out:?}");
}
