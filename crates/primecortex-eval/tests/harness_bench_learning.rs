// T32 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T32 offline injection proof: a scripted fail→retry turn writes
//! exactly one discovered-procedure lesson into the shared data
//! dir; the next instance's FIRST request (same structure,
//! different temp workspace) contains it in the lessons block,
//! a fresh-arm instance does not. Fake/scripted providers only.

use primecortex_eval::harness_bench::{HarnessBank, RunBankOpts, load_bank, run_bank};
use primecortex_provider::fake::FakeProvider;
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

/// Two-instance shell family with identical seed structure.
fn disc_bank() -> PathBuf {
    let task = |id: &str, instance: u64| {
        format!(
            "[[tasks]]\nid = \"{id}\"\nkind = \"shell\"\nprompt = \"tasks/{id}/prompt.txt\"\n\
             seed = \"tasks/{id}/seed\"\nfamily = \"disc\"\ninstance = {instance}\n\
             timeout_secs = 30\n\n[[tasks.checks]]\ntype = \"file_contains\"\n\
             path = \"out.txt\"\ntext = \"one\"\n"
        )
    };
    let prompt = "Create out.txt in the workspace containing the required word.\n";
    let fmt_py = "import sys\n\
                  if \"--compact\" not in sys.argv:\n    \
                  print(\"usage: fmt.py --compact required\", file=sys.stderr)\n    \
                  raise SystemExit(2)\n\
                  open(\"out.txt\", \"w\").write(\"one\")\n";
    let mut files = Vec::new();
    for id in ["disc-1", "disc-2"] {
        files.push((format!("tasks/{id}/prompt.txt"), prompt));
        files.push((format!("tasks/{id}/seed/.keep"), ""));
        files.push((format!("tasks/{id}/seed/input.txt"), "seed-data"));
        files.push((format!("tasks/{id}/seed/fmt.py"), fmt_py));
    }
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), *b)).collect();
    temp_bank(
        "disc-proof",
        &format!(
            "version = 3\nname = \"disc-proof\"\n\n{}{}",
            task("disc-1", 1),
            task("disc-2", 2)
        ),
        &refs,
    )
}

/// Scripted discovery turn: `python3 fmt.py` fails (usage), the
/// `--compact` retry succeeds and writes out.txt, then a clean
/// text finish. Records every request (debug form) like the
/// plumbing rig.
struct DiscoverProvider {
    seen: Arc<Mutex<Vec<String>>>,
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
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(format!("{req:?}"));
        }
        let n = self.turn.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        match n {
            0 => {
                events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: "d1".to_owned(),
                    name: "shell.run".to_owned(),
                    arguments: serde_json::json!({
                        "command": "python3 fmt.py"
                    }),
                })));
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "tool_calls".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            }
            1 => {
                events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: "d2".to_owned(),
                    name: "shell.run".to_owned(),
                    arguments: serde_json::json!({
                        "command": "python3 fmt.py --compact"
                    }),
                })));
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "tool_calls".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            }
            _ => {
                events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            }
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Recording text-only provider (instance 2 under both arms).
struct RecordingProvider {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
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
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(format!("{req:?}"));
        }
        FakeProvider::text_only("ready").stream(req).await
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
async fn discovered_lesson_injected_into_next_instance_first_request() {
    let dir = disc_bank();
    let bank = load_bank(&dir).expect("disc bank loads");
    let persist_dir = dir.join("persist-data");
    let fresh_dir = dir.join("fresh-data");

    // Instance 1 (persist): fail → changed retry → clean finish.
    let seen1 = Arc::new(Mutex::new(Vec::new()));
    let disc: Arc<dyn Provider> = Arc::new(DiscoverProvider {
        seen: Arc::clone(&seen1),
        turn: Arc::new(AtomicUsize::new(0)),
    });
    let opts1 = RunBankOpts {
        data_dir: Some(persist_dir.clone()),
        ..Default::default()
    };
    let rows1 = run_bank(&task_by_id(&bank, "disc-1"), disc, &opts1).await;
    assert!(rows1[0].passed, "instance 1 must pass: {rows1:?}");

    // Exactly one lesson was written, template-distilled.
    let store = primecortex_memory::MemoryStore::open(persist_dir.join("memory.db"))
        .expect("open persist store");
    let lessons = store.all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1, "exactly one lesson: {lessons:?}");
    let lesson_text = lessons[0].text.clone();
    assert!(lesson_text.starts_with("When `python3`"), "{lesson_text}");
    assert!(
        lessons[0].scope_glob.starts_with("fpws:"),
        "fingerprint scope: {}",
        lessons[0].scope_glob
    );
    drop(store);

    // Instance 2 (persist): FIRST request contains the lesson.
    let seen_persist = Arc::new(Mutex::new(Vec::new()));
    let rec_persist: Arc<dyn Provider> = Arc::new(RecordingProvider {
        seen: Arc::clone(&seen_persist),
    });
    let opts_p = RunBankOpts {
        data_dir: Some(persist_dir.clone()),
        ..Default::default()
    };
    let _ = run_bank(&task_by_id(&bank, "disc-2"), rec_persist, &opts_p).await;
    let first_persist = seen_persist
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    if let Some(idx) = first_persist.find("## Lessons (scoped)") {
        // SAFETY-UTF8: `idx` is a boundary in `first_persist` per `find`.
        #[allow(clippy::string_slice)]
        let excerpt_src = &first_persist[idx..];
        let excerpt: String = excerpt_src.chars().take(320).collect();
        eprintln!("INSTANCE2_FIRST_REQUEST_LESSONS_EXCERPT: {excerpt}");
    }
    assert!(
        first_persist.contains(&lesson_text),
        "persist instance 2 first request must contain the lesson"
    );

    // Instance 2 (fresh): same structure, fresh store — no lesson.
    let seen_fresh = Arc::new(Mutex::new(Vec::new()));
    let rec_fresh: Arc<dyn Provider> = Arc::new(RecordingProvider {
        seen: Arc::clone(&seen_fresh),
    });
    let opts_f = RunBankOpts {
        data_dir: Some(fresh_dir),
        ..Default::default()
    };
    let _ = run_bank(&task_by_id(&bank, "disc-2"), rec_fresh, &opts_f).await;
    let first_fresh = seen_fresh
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(
        !first_fresh.contains(&lesson_text),
        "fresh instance 2 must not contain the lesson"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
