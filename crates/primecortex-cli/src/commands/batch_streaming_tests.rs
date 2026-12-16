//! Regression tests for `run_batch_tasks_streaming` ordering:
//! records must reach the callback in input order even when a
//! later task finishes first, while still streaming (each record
//! is emitted as soon as all earlier records have been emitted).

use super::{
    BatchOutcome, BatchRecord, BatchReorderBuffer, panic_batch_record, run_batch_tasks_streaming,
};
use primecortex_core::AgentConfig;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolRegistry;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Scripted provider whose `slow-first` prompt finishes last on
/// purpose: its `stream` waits until another task's `stream` has
/// run (semaphore release, so no lost wakeup whichever task is
/// scheduled first), then sleeps, so the fast task completes
/// first deterministically.
struct SlowHeadProvider {
    fast_done: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl Provider for SlowHeadProvider {
    fn slug(&self) -> &str {
        "slow-head-test"
    }

    fn default_model(&self) -> &str {
        "slow-head-test-model"
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let haystack = serde_json::to_string(&req.messages).unwrap_or_default();
        if haystack.contains("slow-first") {
            let _ = self.fast_done.acquire().await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        } else {
            self.fast_done.add_permits(1);
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta("ready".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Task 0 completes after task 1; the callback must still see
/// index 0 before index 1 (input order is the documented
/// contract, CLI-34's completion-order streaming broke it).
#[tokio::test]
async fn streaming_callback_emits_input_order_when_first_task_finishes_last() {
    let provider: Arc<dyn Provider> = Arc::new(SlowHeadProvider {
        fast_done: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let mut seen: Vec<(usize, String)> = Vec::new();
    run_batch_tasks_streaming(
        provider,
        Arc::new(ToolRegistry::new()),
        AgentConfig::default(),
        None,
        ".".to_owned(),
        vec!["slow-first task".to_owned(), "fast second task".to_owned()],
        2,
        |record| {
            seen.push((record.index, record.prompt.clone()));
            true
        },
    )
    .await;
    assert_eq!(
        seen,
        vec![
            (0, "slow-first task".to_owned()),
            (1, "fast second task".to_owned()),
        ]
    );
}

/// A callback returning `false` (broken pipe) stops consumption:
/// only the first emitted record (index 0) is seen, even though
/// task 1 already completed and task 2 is still unspawned.
#[tokio::test]
async fn streaming_callback_false_stops_consumption_after_first_emitted_record() {
    let provider: Arc<dyn Provider> = Arc::new(SlowHeadProvider {
        fast_done: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let mut seen: Vec<(usize, String)> = Vec::new();
    run_batch_tasks_streaming(
        provider,
        Arc::new(ToolRegistry::new()),
        AgentConfig::default(),
        None,
        ".".to_owned(),
        vec![
            "slow-first task".to_owned(),
            "fast second task".to_owned(),
            "fast third task".to_owned(),
        ],
        2,
        |record| {
            seen.push((record.index, record.prompt.clone()));
            false
        },
    )
    .await;
    assert_eq!(seen, vec![(0, "slow-first task".to_owned())]);
}

fn completed_record(index: usize) -> BatchRecord {
    BatchRecord {
        index,
        prompt: format!("task-{index}"),
        messages: Vec::new(),
        outcome: BatchOutcome {
            completed: true,
            status: "completed".to_owned(),
            summary: "ready".to_owned(),
            tools_run: Vec::new(),
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            millis: 0,
        },
    }
}

/// Direct buffer contract: out-of-order completions are held
/// until the missing prefix arrives, then drain in input order.
#[test]
fn reorder_buffer_holds_out_of_order_records_until_prefix_ready() {
    let mut buffer = BatchReorderBuffer::new();
    buffer.push(completed_record(2));
    buffer.push(completed_record(1));
    assert_eq!(buffer.buffered_len(), 2);
    assert!(buffer.pop_ready().is_none());

    buffer.push(completed_record(0));
    let drained: Vec<usize> = std::iter::from_fn(|| buffer.pop_ready().map(|r| r.index)).collect();
    assert_eq!(drained, vec![0, 1, 2]);

    // A stale index behind the emit frontier is never re-emitted.
    buffer.push(completed_record(1));
    assert_eq!(buffer.buffered_len(), 0);
    assert!(buffer.pop_ready().is_none());
}

/// CLI-40 through the buffer: a panic record keeps its index and
/// slots into input order behind its completed predecessors.
#[test]
fn reorder_buffer_slots_panic_record_at_its_index() {
    let mut buffer = BatchReorderBuffer::new();
    buffer.push(panic_batch_record(1, "task-1".to_owned(), "boom"));
    assert!(buffer.pop_ready().is_none());
    buffer.push(completed_record(0));
    let first = buffer.pop_ready().expect("index 0 ready");
    let second = buffer.pop_ready().expect("panic record ready");
    assert_eq!(first.index, 0);
    assert_eq!(second.index, 1);
    assert_eq!(second.prompt, "task-1");
    assert!(!second.outcome.completed);
    assert!(second.outcome.summary.contains("boom"));
    assert!(buffer.pop_ready().is_none());
}

/// Scripted provider for the stalled-head regression: the
/// `blocker` prompt's `stream` waits until all five fast tasks
/// have started (shared counter, polled with a generous 10 s
/// timeout so the test cannot hang), then records how many fast
/// tasks had started when it was released.
struct BlockedHeadProvider {
    fast_started: Arc<AtomicUsize>,
    blocker_release_count: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for BlockedHeadProvider {
    fn slug(&self) -> &str {
        "blocked-head-test"
    }

    fn default_model(&self) -> &str {
        "blocked-head-test-model"
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let haystack = serde_json::to_string(&req.messages).unwrap_or_default();
        if haystack.contains("blocker") {
            let started = Arc::clone(&self.fast_started);
            let wait = async move {
                loop {
                    if started.load(Ordering::SeqCst) >= 5 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(10), wait).await;
            self.blocker_release_count
                .store(self.fast_started.load(Ordering::SeqCst), Ordering::SeqCst);
        } else {
            self.fast_started.fetch_add(1, Ordering::SeqCst);
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta("ready".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// With concurrency 2 and task 0 blocked, tasks 1..=5 must still
/// start (concurrency stays saturated behind the slow head)
/// before task 0 completes, and the emitted order stays 0..=5.
#[tokio::test]
async fn blocked_head_does_not_stall_concurrency_and_output_stays_in_order() {
    let fast_started = Arc::new(AtomicUsize::new(0));
    let blocker_release_count = Arc::new(AtomicUsize::new(0));
    let provider: Arc<dyn Provider> = Arc::new(BlockedHeadProvider {
        fast_started: Arc::clone(&fast_started),
        blocker_release_count: Arc::clone(&blocker_release_count),
    });
    let mut seen: Vec<usize> = Vec::new();
    run_batch_tasks_streaming(
        provider,
        Arc::new(ToolRegistry::new()),
        AgentConfig::default(),
        None,
        ".".to_owned(),
        vec![
            "blocker task zero".to_owned(),
            "fast task one".to_owned(),
            "fast task two".to_owned(),
            "fast task three".to_owned(),
            "fast task four".to_owned(),
            "fast task five".to_owned(),
        ],
        2,
        |record| {
            seen.push(record.index);
            true
        },
    )
    .await;
    assert_eq!(
        blocker_release_count.load(Ordering::SeqCst),
        5,
        "all fast tasks 1..=5 started before the blocked head completed"
    );
    assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
}
