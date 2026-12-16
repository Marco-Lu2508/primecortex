//! T46 learning-track verdict feed: after 4 instances through
//! the harness-bench learning plumbing (scripted providers,
//! graders in the runner), at least one lesson has helpful >= 1.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_eval::harness_bench::{HarnessBank, RunBankOpts, load_bank, run_bank};
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn uuid_like() -> String {
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

fn temp_bank(name: &str, toml: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-{name}-{}-{uuid}",
        std::process::id(),
        uuid = uuid_like()
    ));
    std::fs::create_dir_all(dir.join("seed")).expect("seed dir");
    for (rel, text) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&path, text).expect("write fixture");
    }
    std::fs::write(dir.join("bank.toml"), toml).expect("bank.toml");
    dir
}

fn disc_bank() -> PathBuf {
    let task = |id: &str, instance: u64| {
        format!(
            "[[tasks]]\nid = \"{id}\"\nkind = \"shell\"\nprompt = \"tasks/{id}/prompt.txt\"\nseed = \"tasks/{id}/seed\"\nfamily = \"disc\"\ninstance = {instance}\ntimeout_secs = 30\n\n[[tasks.checks]]\ntype = \"file_contains\"\npath = \"out.txt\"\ntext = \"one\"\n"
        )
    };
    let prompt = "Create out.txt in the workspace containing the required word.\n";
    let fmt_py = "import sys\nif \"--compact\" not in sys.argv:\n    print(\"usage: fmt.py --compact required\", file=sys.stderr)\n    raise SystemExit(2)\nopen(\"out.txt\", \"w\").write(\"one\")\n";
    let mut files = Vec::new();
    for id in ["disc-1", "disc-2"] {
        files.push((format!("tasks/{id}/prompt.txt"), prompt.to_owned()));
        files.push((format!("tasks/{id}/seed/.keep"), String::new()));
        files.push((format!("tasks/{id}/seed/input.txt"), "seed-data".to_owned()));
        files.push((format!("tasks/{id}/seed/fmt.py"), fmt_py.to_owned()));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    temp_bank(
        "disc-proof-t46",
        &format!(
            "version = 3\nname = \"disc-proof\"\n\n{}{}",
            task("disc-1", 1),
            task("disc-2", 2)
        ),
        &refs,
    )
}

/// Discovery turn: plain call fails, --compact retry succeeds.
struct DiscoverProvider {
    turn: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for DiscoverProvider {
    fn slug(&self) -> &str {
        "fake"
    }
    fn default_model(&self) -> &str {
        "fake-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let n_results = req
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|p| matches!(p, primecortex_types::ContentPart::ToolResult { .. }))
            .count();
        let n = self.turn.fetch_add(1, Ordering::SeqCst);
        let _ = n;
        let mut events = Vec::new();
        if n_results == 0 {
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id: "d1".to_owned(),
                name: "shell.run".to_owned(),
                arguments: serde_json::json!({"command": "python3 fmt.py"}),
            })));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "tool_calls".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        } else if n_results == 1 {
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id: "d2".to_owned(),
                name: "shell.run".to_owned(),
                arguments: serde_json::json!({"command": "python3 fmt.py --compact"}),
            })));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "tool_calls".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Later instance: run the --compact form immediately.
struct CompactProvider {
    turn: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for CompactProvider {
    fn slug(&self) -> &str {
        "fake"
    }
    fn default_model(&self) -> &str {
        "fake-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let n_results = req
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|p| matches!(p, primecortex_types::ContentPart::ToolResult { .. }))
            .count();
        let _ = self.turn.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if n_results == 0 {
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id: format!("c{}", self.turn.load(Ordering::SeqCst)),

                name: "shell.run".to_owned(),
                arguments: serde_json::json!({"command": "python3 fmt.py --compact"}),
            })));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "tool_calls".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn task_by_id(bank: &HarnessBank, id: &str) -> HarnessBank {
    HarnessBank {
        tasks: vec![
            bank.tasks
                .iter()
                .find(|t| t.id == id)
                .expect("task")
                .clone(),
        ],
        ..bank.clone()
    }
}

#[tokio::test]
async fn t46_runner_verdict_moves_helpful_after_four_instances() {
    let dir = disc_bank();
    let bank = load_bank(&dir).expect("disc bank loads");
    let persist_dir = dir.join("persist-data-t46");
    let disc: Arc<dyn Provider> = Arc::new(DiscoverProvider {
        turn: Arc::new(AtomicUsize::new(0)),
    });
    let opts = RunBankOpts {
        data_dir: Some(persist_dir.clone()),
        ..Default::default()
    };
    {
        let baseline_store = primecortex_memory::MemoryStore::open(persist_dir.join("memory.db"))
            .expect("baseline store");
        for (sid, steps) in [("seed-base-a", 9i64), ("seed-base-b", 11)] {
            baseline_store
                .put_session_verdict(&primecortex_memory::SessionVerdictRow {
                    session_id: sid.to_owned(),
                    passed: Some(true),
                    steps: Some(steps),
                    rendered_lesson_ids: Vec::new(),
                    feedback: None,
                    judged_outcome: None,
                    recorded_at: 1_699_000_000 + steps,
                })
                .expect("baseline verdict");
        }
    }
    let rows1 = run_bank(&task_by_id(&bank, "disc-1"), disc, &opts).await;
    assert!(rows1[0].passed, "instance 1 passes: {rows1:?}");
    // Three later instances (4 runs total). Verdicts are keyed by
    // the runner session id (`harness-bench-disc-2`), so repeats
    // are idempotent no-ops; the first passing later instance is
    // the one that verdicits. Later rows are not asserted (their
    // scripted turn may be guard-filtered on repeats).
    for _ in 0..3 {
        let disc2: Arc<dyn Provider> = Arc::new(CompactProvider {
            turn: Arc::new(AtomicUsize::new(0)),
        });
        let _rows = run_bank(&task_by_id(&bank, "disc-2"), disc2, &opts).await;
    }
    let store = primecortex_memory::MemoryStore::open(persist_dir.join("memory.db")).expect("open");
    let utils = store.all_lesson_utilities().expect("utilities");
    let best = utils.iter().map(|u| u.helpful).max().unwrap_or(0);
    assert!(
        best >= 1,
        "after 4 instances at least one lesson has helpful >= 1: {utils:?}"
    );
    let lesson_helpful = store
        .all_lessons()
        .expect("lessons")
        .iter()
        .map(|l| l.helpful)
        .max()
        .unwrap_or(0);
    assert!(
        lesson_helpful >= 1,
        "lessons-table mirror also moved: helpful max {lesson_helpful}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// Keep Arc/Mutex linked for future recording variants.
#[allow(dead_code)]
fn _unused(_: Arc<Mutex<Vec<String>>>) {}
