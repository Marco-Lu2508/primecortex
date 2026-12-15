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
/// outcome). `--output -` (default when omitted) writes to stdout.
/// Exit code: 0 when every task completed, 1 otherwise.
pub(crate) async fn cmd_batch(args: &[String]) -> anyhow::Result<()> {
    let _browser_guard = BrowserCleanupGuard;
    let flags = parse_flags(args)?;
    let Some(file) = flags.positional.first() else {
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
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let cfg = agent_config(flags.reasoning.as_deref());
    let cwd = cwd(&flags);
    let concurrency = flags.max_concurrent.unwrap_or(4);
    let records = run_batch_tasks(provider, tools, cfg, cwd, prompts, concurrency).await;
    // One-shot command end: close every browser session the batch
    // opened (the guard above only sync-closes on unwinds).
    primecortex_tools::close_all_browser_sessions().await;

    let mut jsonl = String::new();
    let mut all_completed = true;
    for record in &records {
        if !record.outcome.completed {
            all_completed = false;
        }
        let line = serde_json::to_string(record)
            .map_err(|e| anyhow::anyhow!("batch: serialize record {}: {e}", record.index))?;
        jsonl.push_str(&line);
        jsonl.push('\n');
    }
    match flags.output.as_deref() {
        None | Some("-") => print!("{jsonl}"),
        Some(path) => {
            std::fs::write(path, &jsonl)
                .map_err(|e| anyhow::anyhow!("batch: write output {path}: {e}"))?;
            eprintln!("batch: wrote {} record(s) to {path}", records.len());
        }
    }
    if !all_completed {
        std::process::exit(1);
    }
    Ok(())
}

/// Internal work item for `run_batch_tasks` (index + prompt).
pub(crate) struct BatchTaskItem {
    pub(crate) index: usize,
    pub(crate) prompt: String,
}

/// Run batch tasks with bounded concurrency; records in input order.
pub(crate) async fn run_batch_tasks(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    prompts: Vec<String>,
    concurrency: usize,
) -> Vec<BatchRecord> {
    let total = prompts.len();
    let items: Vec<BatchTaskItem> = prompts
        .into_iter()
        .enumerate()
        .map(|(index, prompt)| BatchTaskItem { index, prompt })
        .collect();
    // Bounded concurrency via a semaphore; unlimited when 0.
    let semaphore = Arc::new(tokio::sync::Semaphore::new(if concurrency == 0 {
        usize::MAX
    } else {
        concurrency
    }));
    let mut handles = Vec::with_capacity(total);
    for task in items {
        let provider = Arc::clone(&provider);
        let tools = Arc::clone(&tools);
        let cfg = cfg.clone();
        let cwd = cwd.clone();
        let semaphore = Arc::clone(&semaphore);
        handles.push(tokio::spawn(async move {
            // The semaphore is never closed by this command, so
            // acquire only fails if a future change closes it. In
            // that case fail this job with an error record instead
            // of running it unbounded (no permit = no concurrency
            // bound) or panicking the spawned task.
            let _permit = match semaphore.acquire().await {
                Ok(permit) => permit,
                Err(e) => {
                    eprintln!(
                        "batch: task {} not run, concurrency permit unavailable: {e}",
                        task.index
                    );
                    return BatchRecord {
                        index: task.index,
                        prompt: task.prompt,
                        messages: Vec::new(),
                        outcome: BatchOutcome {
                            completed: false,
                            status: "failed".to_owned(),
                            summary: format!(
                                "batch task not run: concurrency permit unavailable: {e}"
                            ),
                            tools_run: Vec::new(),
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            total_tokens: 0,
                            millis: 0,
                        },
                    };
                }
            };
            run_one_batch_task(provider, tools, cfg, cwd, task).await
        }));
    }
    let mut records = Vec::with_capacity(total);
    for handle in handles {
        match handle.await {
            Ok(record) => records.push(record),
            Err(e) => records.push(BatchRecord {
                index: records.len(),
                prompt: String::new(),
                messages: Vec::new(),
                outcome: BatchOutcome {
                    completed: false,
                    status: "failed".to_owned(),
                    summary: format!("batch task panicked: {e}"),
                    tools_run: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: 0,
                    millis: 0,
                },
            }),
        }
    }
    // Handles complete out of order under concurrency; restore input order.
    records.sort_by_key(|r| r.index);
    records
}

/// Run one batch task to a structured record.
pub(crate) async fn run_one_batch_task(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    task: BatchTaskItem,
) -> BatchRecord {
    let started = std::time::Instant::now();
    // Code Mode gate (A3): inner codemode.execute calls run through
    // guardrails (fail-closed without an approver on this surface).
    let agent =
        Agent::new(provider, tools, cfg).with_codemode_gate(format!("batch-{}", task.index));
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
