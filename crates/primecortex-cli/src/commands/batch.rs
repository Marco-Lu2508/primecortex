//! `batch` subcommand: one prompt per line to JSONL, plus the
//! production `@url:` fetcher shared with `run`.

use super::*;

/// Production `@url:` fetcher over the SSRF-guarded `web.fetch` path
/// (the same `WebFetchTool` the model calls; loopback only when the
/// tool allows it — default-deny for private targets).
pub(crate) struct WebFetchUrlFetcher;

#[async_trait::async_trait]
impl primecortex_core::UrlFetcher for WebFetchUrlFetcher {
    async fn fetch_text(&self, url: &str) -> primecortex_types::Result<String> {
        let tool = primecortex_tools::builtins::WebFetchTool;
        let ctx = ToolContext {
            cwd: ".".to_owned(),
            session_id: "at-url".to_owned(),
        };
        let out = tool
            .run(
                &ctx,
                serde_json::json!({ "url": url, "timeout_seconds": 20 }),
            )
            .await?;
        if out.is_error {
            return Err(PrimeCortexError::Tool(format!(
                "web.fetch failed: {}",
                out.content
            )));
        }
        Ok(out
            .content
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned())
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// wave / batch / daemon commands (wave 6: messaging, batch, daemon)
// ---------------------------------------------------------------------------

/// One batch record (ShareGPT-shaped JSONL): the prompt that ran, the
/// full message history (user prompt + assistant reply + tool results),
/// and the structured outcome. Written one JSON object per line.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BatchRecord {
    /// Index of the prompt in the input file (0-based, input order).
    pub(crate) index: usize,
    /// The prompt line that ran.
    pub(crate) prompt: String,
    /// ShareGPT-shaped messages: `[{role, content}, …]` (tool results
    /// use role `tool` with their JSON payload as text).
    pub(crate) messages: Vec<BatchMessage>,
    /// Structured outcome of this task.
    pub(crate) outcome: BatchOutcome,
}

/// One ShareGPT message entry.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BatchMessage {
    /// `user`, `assistant`, or `tool`.
    pub(crate) role: String,
    /// Message text (tool payloads are stringified JSON).
    pub(crate) content: String,
}

/// Structured per-task outcome for batch records.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BatchOutcome {
    /// True when the turn finished cleanly.
    pub(crate) completed: bool,
    /// `completed|incomplete|failed`.
    pub(crate) status: String,
    /// Final assistant text (or the error text).
    pub(crate) summary: String,
    /// Tool calls executed during the turn.
    pub(crate) tools_run: Vec<String>,
    /// Provider-reported prompt tokens.
    pub(crate) prompt_tokens: u64,
    /// Provider-reported completion tokens.
    pub(crate) completion_tokens: u64,
    /// Provider-reported total tokens.
    pub(crate) total_tokens: u64,
    /// Wall-clock milliseconds for this task.
    pub(crate) millis: u64,
}

/// Parse a batch prompt file: one task per line, blank lines and
/// `#`-comment lines skipped. Returns the prompts in file order.
pub(crate) fn parse_batch_prompts(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect()
}

/// Build the ShareGPT-shaped message list for one batch task history.
pub(crate) fn batch_messages(history: &[Message]) -> Vec<BatchMessage> {
    let mut out = Vec::with_capacity(history.len());
    for m in history {
        let role = match m.role {
            primecortex_types::Role::System => "system",
            primecortex_types::Role::User => "user",
            primecortex_types::Role::Assistant => "assistant",
            primecortex_types::Role::Tool => "tool",
        };
        let mut text = String::new();
        for part in &m.content {
            match part {
                primecortex_types::ContentPart::Text { text: t } => text.push_str(t),
                primecortex_types::ContentPart::ToolResult { content, .. } => {
                    text.push_str(&serde_json::to_string(content).unwrap_or_default());
                }
                primecortex_types::ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    text.push_str(&format!("{name}({arguments})"));
                }
                primecortex_types::ContentPart::Thinking { text: t } => text.push_str(t),
                primecortex_types::ContentPart::ThoughtSignature { .. } => {}
                primecortex_types::ContentPart::Media {
                    mime_type,
                    filename,
                    ..
                } => {
                    text.push_str(&format!(
                        "[attachment: {} ({mime_type})]",
                        filename.as_deref().unwrap_or("file")
                    ));
                }
            }
        }
        out.push(BatchMessage {
            role: role.to_owned(),
            content: text,
        });
    }
    out
}

/// `primecortex batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--data-dir DIR]`
///
/// Runs one prompt per line (blank/`#` lines skipped) in parallel with
/// bounded concurrency (default 4, `0` = unlimited) and writes one
/// structured JSONL record per task (ShareGPT-shaped messages +
/// outcome) in input order. `--output -` (default when omitted)
/// writes to stdout. Exit code: 0 when every task completed, 1
/// otherwise.
pub(crate) async fn cmd_batch(args: &[String]) -> anyhow::Result<()> {
    let _browser_guard = BrowserCleanupGuard;
    let flags = parse_flags(args)?;
    let Some(file) = flags.common.positional.first() else {
        eprintln!(
            "usage: primecortex batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--data-dir DIR]"
        );
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("batch: read prompts file {file}: {e}"))?;
    let prompts = parse_batch_prompts(&text);
    if prompts.is_empty() {
        eprintln!("batch: no prompts in {file} (one task per line, blank/# lines skipped)");
        std::process::exit(2);
    }
    let profile = profile_or_exit2(&flags);
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    // CLI-16: batch honours --profile/--personality/--self-refine/
    // --max-context-tokens exactly like `run` (profiled registry +
    // flags agent config + compactor), never the unfiltered rich set.
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let cfg = flags_agent_config(&flags);
    let compactor = build_compactor(&flags);
    let cwd = cwd(&flags);
    let concurrency = flags.schedule.max_concurrent.unwrap_or(4);
    // CLI-34: stream each record to the writer as soon as it and
    // every earlier-index record are complete (input order via a
    // bounded reorder buffer, no whole-batch String), with
    // writeln! error handling so a closed pipe cannot panic the
    // process (exit 101).
    let output_path = match flags.cmd.output.as_deref() {
        None | Some("-") => None,
        Some(path) => Some(path.to_owned()),
    };
    let mut writer: Box<dyn std::io::Write> = match &output_path {
        None => Box::new(std::io::stdout()),
        Some(path) => Box::new(
            std::fs::File::create(path)
                .map_err(|e| anyhow::anyhow!("batch: create output {path}: {e}"))?,
        ),
    };
    let mut all_completed = true;
    let mut write_failed = false;
    let mut count: usize = 0;
    run_batch_tasks_streaming(
        provider,
        tools,
        cfg,
        compactor,
        cwd,
        prompts,
        concurrency,
        |record| {
            if !record.outcome.completed {
                all_completed = false;
            }
            count += 1;
            match write_batch_record(&mut writer, record) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => false,
                Err(e) => {
                    eprintln!("batch: write record {}: {e}", record.index);
                    write_failed = true;
                    false
                }
            }
        },
    )
    .await;
    // One-shot command end: close every browser session the batch
    // opened (the guard above only sync-closes on unwinds).
    primecortex_tools::close_all_browser_sessions().await;
    if let Some(path) = &output_path {
        eprintln!("batch: wrote {count} record(s) to {path}");
    }
    if write_failed {
        std::process::exit(1);
    }
    if !all_completed {
        std::process::exit(1);
    }
    Ok(())
}

/// Serialize+write one batch record as a JSONL line (CLI-34).
pub(crate) fn write_batch_record<W: std::io::Write>(
    writer: &mut W,
    record: &BatchRecord,
) -> std::io::Result<()> {
    let line = serde_json::to_string(record)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    writeln!(writer, "{line}")
}

/// The failed record for a panicked batch task (CLI-40): carries the
/// task's own index/prompt (zipped with its handle before awaiting),
/// never `records.len()`/empty guesses.
pub(crate) fn panic_batch_record(index: usize, prompt: String, error: &str) -> BatchRecord {
    BatchRecord {
        index,
        prompt,
        messages: Vec::new(),
        outcome: BatchOutcome {
            completed: false,
            status: "failed".to_owned(),
            summary: format!("batch task panicked: {error}"),
            tools_run: Vec::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            millis: 0,
        },
    }
}

/// Internal work item for `run_batch_tasks` (index + prompt).
pub(crate) struct BatchTaskItem {
    pub(crate) index: usize,
    pub(crate) prompt: String,
}

/// Bounded reorder buffer for batch records: holds completed
/// records until every earlier-index record has been emitted, so
/// `run_batch_tasks_streaming` can stream in input order.
#[derive(Debug, Default)]
pub(crate) struct BatchReorderBuffer {
    /// Index of the next record to emit.
    next_expected: usize,
    /// Completed records waiting for their predecessors.
    buffered: std::collections::BTreeMap<usize, BatchRecord>,
}

impl BatchReorderBuffer {
    /// An empty buffer expecting index 0 first.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records completed but not yet emitted.
    pub(crate) fn buffered_len(&self) -> usize {
        self.buffered.len()
    }

    /// Buffer one completed record by its input index. A record
    /// behind `next_expected` was already emitted; the streaming
    /// runner produces each index exactly once, so such a record
    /// is dropped defensively instead of being emitted twice.
    pub(crate) fn push(&mut self, record: BatchRecord) {
        if record.index >= self.next_expected {
            self.buffered.insert(record.index, record);
        }
    }

    /// Take the next record when it (and therefore every earlier
    /// record) is ready; `None` while an earlier index is missing.
    pub(crate) fn pop_ready(&mut self) -> Option<BatchRecord> {
        let record = self.buffered.remove(&self.next_expected)?;
        self.next_expected += 1;
        Some(record)
    }
}

/// One completed batch task as delivered by the pending futures:
/// the task's input index/prompt (zipped before awaiting, CLI-40)
/// plus the spawned task's result.
type BatchCompletion = (usize, String, Result<BatchRecord, tokio::task::JoinError>);

/// In-flight batch task futures awaiting their spawned handles.
type BatchPending = futures::stream::FuturesUnordered<
    std::pin::Pin<Box<dyn futures::Future<Output = BatchCompletion> + Send>>,
>;

/// Spawn one batch task and queue its completion on `pending`.
fn spawn_batch_task(
    pending: &mut BatchPending,
    provider: &Arc<dyn Provider>,
    tools: &Arc<ToolRegistry>,
    cfg: &AgentConfig,
    compactor: &Option<Arc<primecortex_core::Compactor>>,
    cwd: &str,
    task: BatchTaskItem,
) {
    let provider = Arc::clone(provider);
    let tools = Arc::clone(tools);
    let cfg = cfg.clone();
    let compactor = compactor.clone();
    let cwd = cwd.to_owned();
    let index = task.index;
    let prompt = task.prompt.clone();
    let handle = tokio::spawn(async move {
        run_one_batch_task(provider, tools, cfg, compactor, cwd, task).await
    });
    pending.push(Box::pin(async move {
        let result = handle.await;
        (index, prompt, result)
    }));
}

/// Run batch tasks with bounded concurrency, invoking `on_record`
/// in INPUT order: a record is emitted as soon as it and every
/// earlier-index record have completed. This keeps CLI-34's
/// streaming (records are written as soon as their prefix is
/// complete, not held to the end of the batch) while correcting
/// CLI-34's completion order back to the documented input order.
/// Out-of-order completions wait in a [`BatchReorderBuffer`].
/// Two bounds apply: at most `concurrency` tasks run at any time
/// (a completion immediately frees a running slot, even while
/// its record waits behind a slow head), and at most
/// `reorder_window` tasks are spawned-but-not-yet-emitted, where
/// `reorder_window = min(total, max(4 * concurrency,
/// concurrency + 64))` (the task total when `concurrency` is 0 =
/// unlimited). Spawning pauses only when the running bound or
/// the reorder window is full, so buffered records stay bounded
/// without stalling concurrency behind a skewed head. The callback returns
/// `false` to stop consuming (e.g. broken pipe): no further
/// records are emitted and no further tasks are spawned.
/// Handles are zipped with their task's index/prompt before
/// awaiting (CLI-40), so a panicked task's record keeps its
/// identity and takes its input-order slot like any completion.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_batch_tasks_streaming<F>(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    compactor: Option<Arc<primecortex_core::Compactor>>,
    cwd: String,
    prompts: Vec<String>,
    concurrency: usize,
    mut on_record: F,
) where
    F: FnMut(&BatchRecord) -> bool,
{
    use futures::StreamExt as _;
    let total = prompts.len();
    if total == 0 {
        return;
    }
    // Running bound: `concurrency` tasks at a time (unlimited =
    // total when 0). Reorder bound: spawned-but-not-yet-emitted
    // tasks at most `reorder_window`, deliberately larger than
    // the running bound so a slow head cannot stall concurrency:
    // completions behind the head buffer up to the window while
    // replacements keep starting.
    let run_limit = if concurrency == 0 { total } else { concurrency };
    let reorder_window = if concurrency == 0 {
        total
    } else {
        concurrency
            .saturating_mul(4)
            .max(concurrency.saturating_add(64))
            .min(total)
    };
    let items: Vec<BatchTaskItem> = prompts
        .into_iter()
        .enumerate()
        .map(|(index, prompt)| BatchTaskItem { index, prompt })
        .collect();
    let mut pending = BatchPending::new();
    let mut reorder = BatchReorderBuffer::new();
    let mut next_to_spawn = 0usize;
    loop {
        // Spawn while both bounds allow: a free running slot
        // (`pending` below `run_limit` -- any completion refills
        // it at once, emitted or merely buffered) and room in
        // the reorder window (`pending` plus buffered below
        // `reorder_window`). Spawning pauses only at these
        // bounds, which keeps the buffer bounded even when an
        // early task finishes last.
        while next_to_spawn < total
            && pending.len() < run_limit
            && pending.len() + reorder.buffered_len() < reorder_window
        {
            let source = &items[next_to_spawn];
            spawn_batch_task(
                &mut pending,
                &provider,
                &tools,
                &cfg,
                &compactor,
                &cwd,
                BatchTaskItem {
                    index: source.index,
                    prompt: source.prompt.clone(),
                },
            );
            next_to_spawn += 1;
        }
        let Some((index, prompt, result)) = pending.next().await else {
            break;
        };
        let record = match result {
            Ok(record) => record,
            Err(e) => panic_batch_record(index, prompt, &e.to_string()),
        };
        reorder.push(record);
        while let Some(ready) = reorder.pop_ready() {
            if !on_record(&ready) {
                // Stop consuming (e.g. broken pipe): emit nothing
                // further and spawn nothing further. Dropping
                // `pending` discards in-flight results without
                // awaiting them, as CLI-34's early stop did.
                return;
            }
        }
    }
}

/// Run one batch task to a structured record.
pub(crate) async fn run_one_batch_task(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    compactor: Option<Arc<primecortex_core::Compactor>>,
    cwd: String,
    task: BatchTaskItem,
) -> BatchRecord {
    let started = std::time::Instant::now();
    // Code Mode gate (A3): inner codemode.execute calls run through
    // guardrails (fail-closed without an approver on this surface).
    let agent =
        Agent::new(provider, tools, cfg).with_codemode_gate(format!("batch-{}", task.index));
    // CLI-16: `--max-context-tokens` compaction, like `run`.
    let agent = match compactor {
        Some(compactor) => agent.with_compactor(compactor),
        None => agent,
    };
    let ctx = ToolContext {
        cwd,
        session_id: format!("batch-{}", task.index),
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = agent
        .run_turn(&mut history, task.prompt.clone(), &ctx)
        .await;
    let millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let structured = match outcome {
        Ok(out) => BatchOutcome {
            completed: out.finished_cleanly,
            status: if out.finished_cleanly {
                "completed"
            } else {
                "incomplete"
            }
            .to_owned(),
            summary: out.text,
            tools_run: out.tools_run,
            prompt_tokens: out.usage.prompt_tokens,
            completion_tokens: out.usage.completion_tokens,
            total_tokens: out.usage.total(),
            millis,
        },
        Err(e) => BatchOutcome {
            completed: false,
            status: "failed".to_owned(),
            summary: e.to_string(),
            tools_run: Vec::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            millis,
        },
    };
    BatchRecord {
        index: task.index,
        prompt: task.prompt,
        messages: batch_messages(&history),
        outcome: structured,
    }
}

#[cfg(test)]
mod batch_record_tests {
    use super::{BatchOutcome, BatchRecord, panic_batch_record, write_batch_record};

    /// CLI-40: a panicked task's record carries its own index/prompt.
    #[test]
    fn panic_record_keeps_task_identity() {
        let record = panic_batch_record(7, "deploy on friday".to_owned(), "boom");
        assert_eq!(record.index, 7);
        assert_eq!(record.prompt, "deploy on friday");
        assert!(!record.outcome.completed);
        assert!(record.outcome.summary.contains("boom"));
    }

    /// CLI-34: one JSONL line per record through the writer.
    #[test]
    fn write_batch_record_writes_one_jsonl_line() {
        let record = BatchRecord {
            index: 2,
            prompt: "hi".to_owned(),
            messages: Vec::new(),
            outcome: BatchOutcome {
                completed: true,
                status: "completed".to_owned(),
                summary: "done".to_owned(),
                tools_run: Vec::new(),
                prompt_tokens: 1,
                completion_tokens: 2,
                total_tokens: 3,
                millis: 4,
            },
        };
        let mut out: Vec<u8> = Vec::new();
        write_batch_record(&mut out, &record).expect("write");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\"index\":2"), "{text}");
    }
}

#[cfg(test)]
#[path = "batch_streaming_tests.rs"]
mod batch_streaming_tests;
