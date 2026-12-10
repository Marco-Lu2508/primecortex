//! Context compaction: keep head + newest turns, summarize the middle.
//!
//! Two layers:
//!
//! - [`compact`] (legacy, pure): collapses the middle into one summary
//!   message that quotes the middle turns verbatim (each capped). No I/O,
//!   kept for the hook-only path (`pre_compact` → target message count)
//!   and existing tests.
//! - [`Compactor`] (service): when the estimated token count exceeds
//!   [`CompactionConfig::max_context_tokens`], the older messages are
//!   sent to the Compactor-role provider (fallback chain ending at the
//!   Worker route, via [`ProviderRegistry`]) and replaced by ONE summary
//!   message. Head (leading system messages) + the newest
//!   [`CompactionConfig::keep_recent`] messages stay verbatim.
//!
//! Fail-safe contract: ANY provider failure (build, stream open, stream
//! error, empty summary) falls back to pure truncation — the newest
//! turns are never lost silently, and a failed service compaction still
//! shrinks the history instead of erroring the turn. The outcome
//! reports which path ran ([`CompactionOutcome::mode`]) so hosts/tests
//! can assert it.
//!
//! Token accounting is an estimate ([`estimate_tokens`]: chars/4, the
//! usual rough heuristic) — providers report exact usage only per turn,
//! and compaction must decide *before* the next model call.

use futures::StreamExt;
use primecortex_provider::routing::{ModelRole, ProviderRegistry};
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_types::{ContentPart, Message, Result, Role};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Rough token estimate for one message's text content (chars / 4).
///
/// Tool calls/results contribute their JSON size; thinking parts count
/// too (they ride along in history). Empty messages estimate to 0.
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> usize {
    let mut chars = 0usize;
    for part in &message.content {
        match part {
            ContentPart::Text { text } | ContentPart::Thinking { text } => {
                chars += text.len();
            }
            ContentPart::ToolCall { arguments, .. } => {
                chars += arguments.to_string().len();
            }
            ContentPart::ToolResult { content, .. } => {
                chars += content.to_string().len();
            }
        }
    }
    chars.div_ceil(4)
}

/// Rough token estimate for a whole history.
#[must_use]
pub fn estimate_tokens(history: &[Message]) -> usize {
    history.iter().map(estimate_message_tokens).sum()
}

/// Compaction knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionConfig {
    /// Token budget: compaction triggers when the estimated history
    /// size exceeds this. `0` disables service compaction entirely
    /// (legacy [`compact`] via hooks still applies).
    pub max_context_tokens: usize,
    /// Newest messages kept verbatim after a compaction.
    pub keep_recent: usize,
    /// Hard cap on the summary message size (chars) so a verbose
    /// summarizer cannot re-blow the budget; longer summaries are
    /// truncated at a char boundary.
    pub max_summary_chars: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: 0,
            keep_recent: 6,
            max_summary_chars: 4_000,
        }
    }
}

impl CompactionConfig {
    /// Enabled service compaction with the given budget (tests, CLI
    /// `--max-context-tokens`).
    #[must_use]
    pub fn with_budget(max_context_tokens: usize, keep_recent: usize) -> Self {
        Self {
            max_context_tokens,
            keep_recent,
            ..Self::default()
        }
    }

    /// Whether service compaction can trigger at all.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.max_context_tokens > 0
    }

    /// Whether `history` is over budget and compaction should run.
    #[must_use]
    pub fn over_budget(&self, history: &[Message]) -> bool {
        self.max_context_tokens > 0 && estimate_tokens(history) > self.max_context_tokens
    }
}

/// Which path produced a compaction result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionMode {
    /// No compaction needed / possible (under budget, nothing to fold).
    None,
    /// The Compactor-role provider produced a real summary.
    Summarized,
    /// Provider failed (or produced nothing usable): pure truncation
    /// fallback. Newest turns intact.
    TruncatedFallback,
}

/// Result of one [`Compactor::compact_if_needed`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutcome {
    /// Resulting history (possibly unchanged).
    pub history: Vec<Message>,
    /// Which path ran.
    pub mode: CompactionMode,
    /// Estimated tokens before compaction.
    pub tokens_before: usize,
    /// Estimated tokens after compaction.
    pub tokens_after: usize,
    /// Provider error detail when `mode` is the fallback (never a secret).
    pub fallback_reason: Option<String>,
}

/// Compact `history` to roughly `target_messages`, keeping the first
/// (system) and newest messages verbatim and collapsing the middle into a
/// single summary message. Returns the (possibly unchanged) history.
///
/// Pure truncation layer: the "summary" quotes the middle verbatim
/// (each message capped so the summary itself cannot blow up). Used by
/// the hook path.
#[must_use]
pub fn compact(history: Vec<Message>, target_messages: usize) -> Vec<Message> {
    if history.len() <= target_messages || target_messages < 3 {
        return history;
    }
    let keep_head = 1usize;
    let keep_tail = target_messages.saturating_sub(2).max(1);
    let split = history.len().saturating_sub(keep_tail);
    let (head, tail) = history.split_at(split.min(history.len()));
    let head = &head[..head.len().min(keep_head.max(1))];
    let middle = &history[head.len()..split];
    let mut summary = String::from("[context compacted]\n");
    for m in middle {
        let text = m.plain_text();
        if !text.is_empty() {
            // Cap one quoted turn so a huge tool result cannot make the
            // "summary" larger than what it replaces.
            let capped: String = text.chars().take(500).collect();
            summary.push_str(&capped);
            summary.push('\n');
        }
    }
    let mut out: Vec<Message> = head.to_vec();
    out.push(Message::system(summary.trim_end().to_owned()));
    out.extend(tail.iter().cloned());
    out
}

/// Split `history` into (head, middle, tail): leading system messages,
/// the foldable middle, and the newest `keep_recent` verbatim.
fn split_history(
    history: &[Message],
    keep_recent: usize,
) -> (Vec<Message>, Vec<Message>, Vec<Message>) {
    let mut head_end = 0usize;
    while head_end < history.len() && history[head_end].role == Role::System {
        head_end += 1;
    }
    // Never fold the head into the middle, and never let the tail eat
    // the head: the middle is everything between them.
    let tail_start = history.len().saturating_sub(keep_recent).max(head_end);
    let head = history[..head_end].to_vec();
    let middle = history[head_end..tail_start].to_vec();
    let tail = history[tail_start..].to_vec();
    (head, middle, tail)
}

/// Render the middle turns as a plain-text transcript for the summarizer.
fn render_transcript(middle: &[Message]) -> String {
    let mut out = String::new();
    for m in middle {
        let role = match m.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let text = m.plain_text();
        if !text.is_empty() {
            out.push_str(role);
            out.push_str(": ");
            out.push_str(&text);
            out.push('\n');
        }
    }
    out
}

const SUMMARIZE_SYSTEM: &str = "You compress conversation history for an agent that has limited context. \
Write a faithful, compact summary that preserves every decision, fact, file path, command, \
identifier and open task from the transcript. Drop pleasantries and repetition. \
Output ONLY the summary text, no preamble.";

const SUMMARY_PREFIX: &str = "[compacted summary of earlier conversation]\n";

/// Hard cap (chars) for the truncation-fallback summary: quoted turns,
/// each capped, until this total — the fallback must actually shrink.
const FALLBACK_SUMMARY_CAP: usize = 1_000;
/// Per-turn quote cap inside the fallback summary.
const FALLBACK_TURN_CAP: usize = 200;

/// The compaction service: summarizes over-budget history through the
/// Compactor role (fallback chain via [`ProviderRegistry`]), or through
/// an explicitly injected provider chain ([`Compactor::with_providers`],
/// tests/embedders that already resolved providers themselves).
pub struct Compactor {
    registry: Option<Arc<ProviderRegistry>>,
    providers: Option<Vec<Arc<dyn Provider>>>,
    cfg: CompactionConfig,
}

impl Compactor {
    /// Build from a provider registry + config. The registry resolves
    /// `ModelRole::Compactor` first and falls back to the Worker route
    /// (see `ProviderRegistry::fallback_chain`).
    #[must_use]
    pub fn new(registry: Arc<ProviderRegistry>, cfg: CompactionConfig) -> Self {
        Self {
            registry: Some(registry),
            providers: None,
            cfg,
        }
    }

    /// Build from an explicit provider chain (tried in order). Used by
    /// tests (fake/failing providers) and by embedders that resolved
    /// their own chain.
    #[must_use]
    pub fn with_providers(providers: Vec<Arc<dyn Provider>>, cfg: CompactionConfig) -> Self {
        Self {
            registry: None,
            providers: Some(providers),
            cfg,
        }
    }

    /// The compaction config.
    #[must_use]
    pub const fn config(&self) -> &CompactionConfig {
        &self.cfg
    }

    /// Compact `history` if it is over the token budget.
    ///
    /// - Under budget (or disabled): returns the history unchanged with
    ///   [`CompactionMode::None`].
    /// - Nothing foldable (head + tail already cover everything):
    ///   `None` as well — a summary of nothing helps no one.
    /// - Provider summary succeeds: head verbatim + ONE summary message
    ///   + newest `keep_recent` verbatim ([`CompactionMode::Summarized`]).
    /// - Any provider failure: pure-truncation fallback
    ///   ([`CompactionMode::TruncatedFallback`], reason recorded);
    ///   the newest turns are kept verbatim, never silently dropped.
    ///
    /// Fallback chain: each provider in the Compactor chain is tried in
    /// order; the first usable summary wins. Only when every attempt
    /// fails (or yields empty text) does the truncation fallback run.
    pub async fn compact_if_needed(&self, history: Vec<Message>) -> CompactionOutcome {
        self.compact_inner(history, None).await
    }

    /// Like [`Compactor::compact_if_needed`] but honours a cancellation
    /// token while the summarizer streams (the agent loop passes its
    /// turn token). A cancelled summarization degrades to the
    /// truncation fallback; the loop's next step observes the token and
    /// ends the turn as cancelled.
    pub async fn compact_if_needed_cancellable(
        &self,
        history: Vec<Message>,
        cancel: &CancellationToken,
    ) -> CompactionOutcome {
        self.compact_inner(history, Some(cancel)).await
    }

    async fn compact_inner(
        &self,
        history: Vec<Message>,
        cancel: Option<&CancellationToken>,
    ) -> CompactionOutcome {
        let tokens_before = estimate_tokens(&history);
        let unchanged = |history: Vec<Message>| CompactionOutcome {
            tokens_after: tokens_before,
            history,
            mode: CompactionMode::None,
            tokens_before,
            fallback_reason: None,
        };
        if !self.cfg.enabled() || tokens_before <= self.cfg.max_context_tokens {
            return unchanged(history);
        }
        let (head, middle, tail) = split_history(&history, self.cfg.keep_recent);
        if middle.is_empty() {
            return unchanged(history);
        }
        let transcript = render_transcript(&middle);
        if transcript.trim().is_empty() {
            return fallback_outcome(
                head,
                &middle,
                tail,
                tokens_before,
                "middle turns carry no text to summarize".to_owned(),
            );
        }
        match self.summarize(&transcript, cancel).await {
            Ok(Some(summary)) => {
                let summary = cap_summary(&summary, self.cfg.max_summary_chars);
                let mut out = head;
                out.push(Message::system(format!("{SUMMARY_PREFIX}{summary}")));
                out.extend(tail);
                let tokens_after = estimate_tokens(&out);
                CompactionOutcome {
                    history: out,
                    mode: CompactionMode::Summarized,
                    tokens_before,
                    tokens_after,
                    fallback_reason: None,
                }
            }
            Ok(None) => fallback_outcome(
                head,
                &middle,
                tail,
                tokens_before,
                "compactor returned an empty summary".to_owned(),
            ),
            Err(e) => fallback_outcome(
                head,
                &middle,
                tail,
                tokens_before,
                format!("compactor unavailable ({e}); truncated instead"),
            ),
        }
    }

    /// Try the provider chain in order; first non-empty summary wins.
    /// `Err` only when no attempt produced a usable summary — the
    /// caller then runs the truncation fallback.
    async fn summarize(
        &self,
        transcript: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<String>> {
        let chain: Vec<Arc<dyn Provider>> = match &self.providers {
            Some(providers) => providers.clone(),
            None => {
                let registry = self.registry.as_ref().ok_or_else(|| {
                    primecortex_types::PrimeCortexError::Provider(
                        "compactor has neither registry nor providers".to_owned(),
                    )
                })?;
                registry.fallback_chain(ModelRole::Compactor)?
            }
        };
        let mut last_err: Option<String> = None;
        for provider in &chain {
            match summarize_with(provider, transcript, cancel).await {
                Ok(Some(text)) => return Ok(Some(text)),
                Ok(None) => {
                    last_err = Some("empty summary".to_owned());
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
        }
        Err(primecortex_types::PrimeCortexError::Provider(
            last_err.unwrap_or_else(|| "no compactor provider in chain".to_owned()),
        ))
    }
}

/// Truncation fallback: head + one capped quoted summary + newest tail,
/// verbatim. Guaranteed to keep every tail turn (no silent loss) and,
/// for a non-trivial middle, to shrink the estimated token count.
fn fallback_outcome(
    head: Vec<Message>,
    middle: &[Message],
    tail: Vec<Message>,
    tokens_before: usize,
    reason: String,
) -> CompactionOutcome {
    let mut summary = String::from("[context compacted]\n");
    for m in middle {
        if summary.len() >= FALLBACK_SUMMARY_CAP {
            break;
        }
        let text = m.plain_text();
        if !text.is_empty() {
            let capped: String = text.chars().take(FALLBACK_TURN_CAP).collect();
            summary.push_str(&capped);
            summary.push('\n');
        }
    }
    let mut out = head;
    out.push(Message::system(summary.trim_end().to_owned()));
    out.extend(tail);
    let tokens_after = estimate_tokens(&out);
    CompactionOutcome {
        history: out,
        mode: CompactionMode::TruncatedFallback,
        tokens_before,
        tokens_after,
        fallback_reason: Some(reason),
    }
}

/// Cap a summary at `max_chars` on a char boundary (no split UTF-8).
fn cap_summary(summary: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    summary.chars().take(max_chars).collect()
}

/// One summarization attempt through one provider. Returns `Ok(None)`
/// for an empty/whitespace-only summary (try the next chain link).
/// Honours `cancel` while streaming when given.
async fn summarize_with(
    provider: &Arc<dyn Provider>,
    transcript: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Option<String>> {
    let req = CompletionRequest {
        system: SUMMARIZE_SYSTEM.to_owned(),
        messages: vec![Message::user(transcript.to_owned())],
        tools: Vec::new(),
        reasoning_effort: "low".to_owned(),
        max_tokens: Some(1024),
        response_format: None,
    };
    let mut stream = provider.stream(req).await?;
    let mut text = String::new();
    loop {
        let next = match cancel {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => None,
                next = stream.next() => next,
            },
            None => stream.next().await,
        };
        let Some(event) = next else {
            if cancel.is_some_and(|t| t.is_cancelled()) {
                return Err(primecortex_types::PrimeCortexError::Provider(
                    "compaction cancelled".to_owned(),
                ));
            }
            break;
        };
        match event? {
            ProviderEvent::TextDelta(delta) => text.push_str(&delta),
            ProviderEvent::Done { .. } => break,
            ProviderEvent::ThinkingDelta(_) | ProviderEvent::ToolCall(_) => {}
        }
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_provider::routing::RoutingConfig;
    use primecortex_types::PrimeCortexError;

    /// Provider whose stream always fails (fallback-path fixture only).
    struct FailProvider;
    #[async_trait]
    impl Provider for FailProvider {
        fn slug(&self) -> &str {
            "fail"
        }
        fn default_model(&self) -> &str {
            "fail-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            Err(PrimeCortexError::Provider(
                "boom: compactor down".to_owned(),
            ))
        }
    }

    fn long_history(turns: usize, words_per_turn: usize) -> Vec<Message> {
        let filler = "wort ".repeat(words_per_turn);
        let mut history = vec![Message::system("Du bist PrimeCortex.")];
        for i in 0..turns {
            history.push(Message::user(format!("turn {i} {filler}")));
            history.push(Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text {
                    text: format!("antwort {i} {filler}"),
                }],
            });
        }
        history
    }

    #[test]
    fn estimate_counts_text_by_chars_over_four() {
        let m = Message::user("12345678");
        assert_eq!(estimate_message_tokens(&m), 2);
        assert_eq!(estimate_tokens(&[]), 0);
        assert!(estimate_tokens(&long_history(5, 20)) > 0);
    }

    #[tokio::test]
    async fn under_budget_is_unchanged_none() {
        let compactor = Compactor::with_providers(
            vec![Arc::new(FakeProvider::text_only("x"))],
            CompactionConfig::with_budget(1_000_000, 4),
        );
        let history = long_history(3, 5);
        let out = compactor.compact_if_needed(history.clone()).await;
        assert_eq!(out.mode, CompactionMode::None);
        assert_eq!(out.history, history);
        assert_eq!(out.tokens_after, out.tokens_before);
    }

    #[tokio::test]
    async fn summarized_path_folds_middle_to_one_message() {
        let compactor = Compactor::with_providers(
            vec![Arc::new(FakeProvider::text_only(
                "Nutzer fragte nach Turn-Themen; Entscheidungen: keine.",
            ))],
            CompactionConfig::with_budget(200, 4),
        );
        let history = long_history(10, 30);
        let newest = history.last().expect("last").plain_text();
        let out = compactor.compact_if_needed(history).await;
        assert_eq!(out.mode, CompactionMode::Summarized, "{out:?}");
        assert!(out.tokens_after < out.tokens_before, "{out:?}");
        // Head verbatim.
        assert_eq!(out.history[0].role, Role::System);
        assert!(out.history[0].plain_text().contains("PrimeCortex"));
        // Exactly one summary message carrying the provider's text.
        let summaries: Vec<&Message> = out
            .history
            .iter()
            .filter(|m| m.plain_text().contains("compacted summary"))
            .collect();
        assert_eq!(summaries.len(), 1, "{:?}", out.history.len());
        assert!(
            summaries[0]
                .plain_text()
                .contains("Nutzer fragte nach Turn-Themen"),
            "summary must carry provider text: {}",
            summaries[0].plain_text()
        );
        // Newest turn verbatim at the end; structure head+summary+tail(4).
        assert_eq!(out.history.last().expect("last").plain_text(), newest);
        assert_eq!(out.history.len(), 6, "got {}", out.history.len());
        assert!(out.fallback_reason.is_none());
    }

    #[tokio::test]
    async fn summarized_path_via_registry_compactor_role() {
        // RoutingConfig::fake() routes every role (incl. Compactor) to
        // the registry fake, which answers "ready".
        let registry = Arc::new(ProviderRegistry::new(RoutingConfig::fake()));
        let compactor = Compactor::new(registry, CompactionConfig::with_budget(200, 4));
        let out = compactor.compact_if_needed(long_history(10, 30)).await;
        assert_eq!(out.mode, CompactionMode::Summarized, "{out:?}");
        assert!(
            out.history
                .iter()
                .any(|m| m.plain_text().contains("compacted summary")
                    && m.plain_text().contains("ready")),
            "{:?}",
            out.history
                .iter()
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn provider_error_falls_back_to_truncation_keeping_newest() {
        let compactor = Compactor::with_providers(
            vec![Arc::new(FailProvider)],
            CompactionConfig::with_budget(200, 4),
        );
        let history = long_history(10, 30);
        let newest = history.last().expect("last").plain_text();
        let out = compactor.compact_if_needed(history).await;
        assert_eq!(out.mode, CompactionMode::TruncatedFallback, "{out:?}");
        assert!(
            out.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("boom")),
            "{:?}",
            out.fallback_reason
        );
        assert!(out.tokens_after < out.tokens_before, "{out:?}");
        // Newest turn survives verbatim (no silent loss of recent turns).
        assert!(
            out.history.iter().any(|m| m.plain_text() == newest),
            "newest turn must survive fallback"
        );
        assert!(out.history[0].plain_text().contains("PrimeCortex"));
        assert_eq!(out.history.len(), 6, "head + fallback summary + tail(4)");
    }

    #[tokio::test]
    async fn empty_summary_falls_back_too() {
        let compactor = Compactor::with_providers(
            vec![Arc::new(FakeProvider::text_only(""))],
            CompactionConfig::with_budget(200, 4),
        );
        let history = long_history(10, 30);
        let newest = history.last().expect("last").plain_text();
        let out = compactor.compact_if_needed(history).await;
        assert_eq!(out.mode, CompactionMode::TruncatedFallback, "{out:?}");
        assert!(out.history.iter().any(|m| m.plain_text() == newest));
    }

    #[tokio::test]
    async fn chain_tries_next_provider_after_failure() {
        let compactor = Compactor::with_providers(
            vec![
                Arc::new(FailProvider),
                Arc::new(FakeProvider::text_only("second link summary")),
            ],
            CompactionConfig::with_budget(200, 4),
        );
        let out = compactor.compact_if_needed(long_history(10, 30)).await;
        assert_eq!(out.mode, CompactionMode::Summarized, "{out:?}");
        assert!(
            out.history
                .iter()
                .any(|m| m.plain_text().contains("second link summary"))
        );
    }

    #[tokio::test]
    async fn summarize_with_empty_text_is_none_not_summary() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only(""));
        assert_eq!(
            summarize_with(&provider, "user: hello", None)
                .await
                .expect("call"),
            None
        );
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("  \n "));
        assert_eq!(
            summarize_with(&provider, "user: hello", None)
                .await
                .expect("call"),
            None
        );
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("real summary"));
        assert_eq!(
            summarize_with(&provider, "user: hello", None)
                .await
                .expect("call"),
            Some("real summary".to_owned())
        );
    }

    #[tokio::test]
    async fn over_budget_but_nothing_foldable_is_none() {
        let compactor = Compactor::with_providers(
            vec![Arc::new(FakeProvider::text_only("ready"))],
            CompactionConfig::with_budget(10, 6),
        );
        // head(1) + 2 messages, keep_recent=6 covers everything.
        let history = vec![
            Message::system("s"),
            Message::user("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Message::user("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ];
        let out = compactor.compact_if_needed(history.clone()).await;
        assert_eq!(out.mode, CompactionMode::None);
        assert_eq!(out.history, history);
    }

    #[test]
    fn split_keeps_leading_system_out_of_middle() {
        let history = vec![
            Message::system("s1"),
            Message::system("s2"),
            Message::user("u1"),
            Message::user("u2"),
            Message::user("u3"),
        ];
        let (head, middle, tail) = split_history(&history, 2);
        assert_eq!(head.len(), 2);
        assert_eq!(middle.len(), 1);
        assert_eq!(tail.len(), 2);
        // keep_recent larger than the foldable part: middle empty.
        let (_, middle, tail) = split_history(&history, 10);
        assert!(middle.is_empty());
        assert_eq!(tail.len(), 3);
    }

    #[test]
    fn cap_summary_respects_char_limit() {
        assert_eq!(cap_summary("abcdef", 3), "abc");
        assert_eq!(cap_summary("abcdef", 0), "");
        assert_eq!(cap_summary("abc", 10), "abc");
    }

    #[test]
    fn legacy_compact_still_shrinks_by_message_count() {
        let h = vec![Message::user("a"), Message::user("b")];
        assert_eq!(compact(h.clone(), 10).len(), 2);
        let h: Vec<Message> = (0..20)
            .map(|i| Message::user(format!("turn {i}")))
            .collect();
        let out = compact(h, 6);
        assert!(out.len() <= 6, "got {}", out.len());
        assert!(out.iter().any(|m| m.plain_text().contains("compacted")));
    }
}
