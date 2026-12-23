//! Runaway-output guard tests (W5 T33): scripted fake providers
//! only — length finishes, truncated tool calls, degenerate loops.

use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use primecortex_tools::ToolContext;

use super::super::*;
use super::common::*;

type Round = Vec<ProviderEvent>;
type Captured = Arc<Mutex<Vec<(String, String, Option<u32>)>>>;

#[derive(Default)]
struct Scripted {
    rounds: Mutex<std::collections::VecDeque<Round>>,
    calls: AtomicUsize,
    captured: Captured,
}

#[async_trait]
impl Provider for Scripted {
    fn slug(&self) -> &str {
        "runaway-script"
    }
    fn default_model(&self) -> &str {
        "runaway-script-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.captured.lock() {
            let joined: String = req
                .messages
                .iter()
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            g.push((req.system.clone(), joined, req.max_tokens));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let round = self
            .rounds
            .lock()
            .expect("rounds lock")
            .pop_front()
            .unwrap_or_default();
        Ok(Box::pin(futures::stream::iter(
            round.into_iter().map(Ok).collect::<Vec<_>>(),
        )))
    }
}

fn done(finish: &str, prompt: u32, completion: u32) -> ProviderEvent {
    ProviderEvent::Done {
        finish_reason: finish.to_owned(),
        prompt_tokens: Some(prompt),
        completion_tokens: Some(completion),
    }
}

fn text_round(text: &str, finish: &str, completion: u32) -> Round {
    vec![
        ProviderEvent::TextDelta(text.to_owned()),
        done(finish, 10, completion),
    ]
}

fn loop_rounds(n: usize) -> Round {
    let mut events = Vec::new();
    for _ in 0..n {
        events.push(ProviderEvent::TextDelta(
            "I will repeat this exact phrase again and again.\n".to_owned(),
        ));
    }
    events.push(done("stop", 10, 900));
    events
}

fn rig(rounds: Vec<Round>, cfg: AgentConfig) -> (Agent, Arc<Scripted>) {
    let provider = Arc::new(Scripted {
        rounds: Mutex::new(rounds.into_iter().collect()),
        ..Scripted::default()
    });
    let agent = Agent::new(Arc::clone(&provider) as Arc<dyn Provider>, registry(), cfg);
    (agent, provider)
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-runaway".into(),
    }
}

#[tokio::test]
async fn length_text_recovers_and_continues_concisely() {
    let (agent, provider) = rig(
        vec![
            text_round("partial answer without an ending", "length", 16384),
            text_round(" continued concisely.", "stop", 5),
        ],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "recovered once");
    assert!(out.text.contains("continued concisely"), "{out:?}");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(
        !out.runaway.output_truncated && !out.runaway.degenerate_output,
        "{out:?}"
    );
    assert_eq!(out.runaway.finish_length, 1, "{out:?}");
    assert_eq!(out.runaway.truncation_recoveries, 1, "{out:?}");
    assert_eq!(out.runaway.max_step_output_tokens, 16384, "{out:?}");
    let seen = provider.captured.lock().expect("captured").clone();
    assert!(
        seen[1].1.contains("cut at 16384 tokens"),
        "nudge names the cut: {}",
        seen[1].1
    );
}

#[tokio::test]
async fn length_truncated_tool_call_never_executes() {
    let malformed = primecortex_provider::parse_tool_arguments("{\"path\": \"x.txt\", \"con");
    let round1 = vec![
        ProviderEvent::ToolCall(call_req("c1", "fs.read", malformed)),
        done("length", 10, 16384),
    ];
    let (agent, provider) = rig(
        vec![
            round1,
            text_round("retrying with a smaller call", "stop", 5),
        ],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(
        out.tools_run.is_empty(),
        "truncated call not executed: {out:?}"
    );
    let results = tool_results(&history);
    assert!(
        results
            .iter()
            .any(|(_, t)| t.contains("split large writes")),
        "tool-style recovery message: {results:?}"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert!(out.text.contains("retrying with a smaller call"), "{out:?}");
}

#[tokio::test]
async fn length_exhaustion_stops_honestly_after_two_recoveries() {
    let (agent, provider) = rig(
        vec![
            text_round("cut one", "length", 100),
            text_round("cut two", "length", 100),
            text_round("cut three", "length", 100),
            text_round("never reached", "stop", 5),
        ],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        3,
        "call + 2 recoveries"
    );
    assert!(!out.finished_cleanly, "{out:?}");
    assert_eq!(out.stop_reason(), "output_truncated", "{out:?}");
    assert!(out.text.contains("cut three"), "{out:?}");
}

#[tokio::test]
async fn degenerate_loop_aborts_and_retries_once_with_note() {
    let (agent, provider) = rig(
        vec![loop_rounds(30), text_round("short answer", "stop", 5)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "one retry");
    assert!(!out.text.contains("repeat this exact phrase"), "{out:?}");
    assert!(out.text.contains("short answer"), "{out:?}");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(out.runaway.degenerate_aborts, 1, "{out:?}");
    let seen = provider.captured.lock().expect("captured").clone();
    assert!(
        seen[1].0.contains("repetitive"),
        "corrective system note on retry: {}",
        seen[1].0
    );
}

#[tokio::test]
async fn degenerate_loop_twice_stops_honestly() {
    let (agent, provider) = rig(
        vec![loop_rounds(30), loop_rounds(30)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "abort + one retry"
    );
    assert!(!out.finished_cleanly, "{out:?}");
    assert_eq!(out.stop_reason(), "degenerate_output", "{out:?}");
    assert!(!out.text.contains("repeat this exact phrase"), "{out:?}");
}

#[tokio::test]
async fn aborted_partial_counts_toward_turn_budget() {
    // Retry alone reports 150 tokens; cap 200. The aborted loop
    // partial (hundreds of chars, chars/4 estimate) must push the
    // turn over the cap honestly.
    let cfg = AgentConfig {
        budget: AgentBudget {
            max_turn_tokens: Some(200),
            max_session_tokens: None,
        },
        ..AgentConfig::default()
    };
    let retry = vec![
        ProviderEvent::TextDelta("short answer".to_owned()),
        done("stop", 100, 50),
    ];
    let (agent, _provider) = rig(vec![loop_rounds(30), retry], cfg);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.budget_exhausted, "{out:?}");
    let total = agent.session_usage().total();
    assert!(
        total > 200 && total < 500,
        "session ledger counts aborted partial estimate, not the unread scripted Done: {total}"
    );
}

#[tokio::test]
async fn legitimate_repetitive_content_passes_the_guard() {
    let mut csv = String::from("id,value,category\n");
    for i in 0..120 {
        csv.push_str(&format!(
            "{i},{}, {}\n",
            i * 7,
            ["alpha", "beta", "gamma"][i % 3]
        ));
    }
    let mut code = String::from("```rust\n");
    for i in 0..80 {
        code.push_str(&format!("let value_{i} = compute_{i}({i});\n"));
    }
    code.push_str("```\n");
    let mut table = String::from("| name | value |\n| --- | ---: |\n");
    for i in 0..80 {
        table.push_str(&format!("| row-{i} | {} |\n", i * 3));
    }
    let body = format!("{csv}\n{code}\n{table}");
    let (agent, provider) = rig(vec![text_round(&body, "stop", 400)], AgentConfig::default());
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "no abort, no retry"
    );
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(out.text, body);
}

#[tokio::test]
async fn legitimate_json_array_passes_the_guard() {
    // 60 structured JSON records sharing the same schema keys and a common city/prefix
    // must not false-trip the word-ngram detector when their record payloads differ.
    let mut entries = Vec::new();
    for i in 0..60 {
        let item = [
            "Oak Desk Chair",
            "Oak Dining Table",
            "Oak Accent Chair",
            "Oak Lounge Chair",
            "Oak Coffee Table",
            "Oak Console Table",
            "Oak Writing Desk",
            "Oak Bookcase",
            "Oak Dresser",
            "Oak Bed Frame",
            "Oak Sideboard",
            "Oak Nightstand",
        ][i % 12];
        let year = 2036 + (i / 12);
        let units = 880 + (i % 4) * 10;
        entries.push(format!(
            "{{\"city\": \"Chicago\", \"item\": \"{item}\", \"year\": {year}, \"units\": {units}}}"
        ));
    }
    let body = format!("{{\"records\": [{}]}}", entries.join(", "));
    let (agent, provider) = rig(
        vec![text_round(&body, "stop", 1500)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "no abort, no retry on valid JSON array"
    );
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(out.runaway.degenerate_aborts, 0, "{out:?}");
    assert_eq!(out.text, body);
}

#[tokio::test]
async fn short_phrase_cycle_still_aborts_and_retries() {
    let mut events = Vec::new();
    for _ in 0..30 {
        events.push(ProviderEvent::TextDelta(
            "Please try again later. ".to_owned(),
        ));
    }
    events.push(done("stop", 10, 900));
    let (agent, provider) = rig(
        vec![events, text_round("recovered", "stop", 5)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "short cycle retried"
    );
    assert_eq!(out.runaway.degenerate_aborts, 1, "{out:?}");
    assert_eq!(out.text, "recovered", "{out:?}");
}

#[tokio::test]
async fn default_cap_reaches_request_and_explicit_none_is_provider_default() {
    let (agent, provider) = rig(vec![text_round("ok", "stop", 1)], AgentConfig::default());
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    let seen = provider.captured.lock().expect("captured").clone();
    assert_eq!(
        seen[0].2,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        "default cap sent"
    );

    let cfg = AgentConfig {
        max_output_tokens: None,
        ..AgentConfig::default()
    };
    let (agent, provider) = rig(vec![text_round("ok", "stop", 1)], cfg);
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    let seen = provider.captured.lock().expect("captured").clone();
    assert_eq!(seen[0].2, None, "explicit None = provider default");
}

#[tokio::test]
async fn char_run_and_thinking_loop_both_abort_and_retry() {
    // Identical-character run in the text channel.
    let run = vec![
        ProviderEvent::TextDelta("x".repeat(500)),
        done("stop", 10, 900),
    ];
    let (agent, provider) = rig(
        vec![run, text_round("recovered", "stop", 5)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "char run retried");
    assert_eq!(out.text, "recovered", "{out:?}");

    // Repetition loop in the thinking channel.
    let mut think = Vec::new();
    for _ in 0..30 {
        think.push(ProviderEvent::ThinkingDelta(
            "I keep thinking the same looped thought here.\n".to_owned(),
        ));
    }
    think.push(done("stop", 10, 900));
    let (agent, provider) = rig(
        vec![think, text_round("recovered", "stop", 5)],
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "thinking loop retried"
    );
    assert_eq!(out.text, "recovered", "{out:?}");
    assert_eq!(out.runaway.degenerate_aborts, 1, "{out:?}");
}

/// Ends its first replies with `reason` and nothing else.
struct BreaksOff {
    reason: &'static str,
    times: usize,
    asked: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl primecortex_provider::Provider for BreaksOff {
    fn slug(&self) -> &str {
        "fake"
    }
    fn default_model(&self) -> &str {
        "fake-model"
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
        use primecortex_provider::ProviderEvent;
        let mut asked = self.asked.lock().expect("asked");
        asked.push(
            req.messages
                .last()
                .map(Message::plain_text)
                .unwrap_or_default(),
        );
        let broken = asked.len() <= self.times;
        let mut events = Vec::new();
        if !broken {
            events.push(Ok(ProviderEvent::TextDelta("all done".to_owned())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: if broken { self.reason } else { "stop" }.to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[tokio::test]
async fn a_reply_that_breaks_off_is_asked_to_go_on() {
    for (reason, times, requests, clean) in [
        ("MALFORMED_FUNCTION_CALL", 1, 2, true),
        ("TOO_MANY_TOOL_CALLS", 2, 3, true),
        // It does not try forever, and a refusal is final.
        ("MALFORMED_FUNCTION_CALL", 9, 3, false),
        ("SAFETY", 9, 1, false),
    ] {
        let provider = Arc::new(BreaksOff {
            reason,
            times,
            asked: std::sync::Mutex::default(),
        });
        let agent = Agent::new(
            Arc::clone(&provider) as Arc<dyn primecortex_provider::Provider>,
            Arc::new(primecortex_tools::ToolRegistry::new()),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: format!("s-broken-{reason}-{times}"),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "play the game", &ctx)
            .await
            .expect("turn");
        let asked = provider.asked.lock().expect("asked").clone();
        assert_eq!(asked.len(), requests, "{reason} {times}: {asked:?}");
        assert_eq!(out.finished_cleanly, clean, "{reason} {times}");
        if requests > 1 {
            assert!(asked[1].starts_with(runaway::HARNESS_NOTE), "{}", asked[1]);
            assert!(asked[1].contains(&reason.to_ascii_lowercase()));
        }
    }
}
