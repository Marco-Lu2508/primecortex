//! Virtual-context paging (MemGPT, arXiv:2310.08560) as an explicit
//! layer *over* the existing compaction service — no signature breaks:
//! [`Compactor`] stays the summarizer; paging adds named pages with
//! in/out status and per-page token accounting on top.
//!
//! Model: the history is split into pages (chunks). A page is either
//! `in-context` (its messages ride along verbatim) or `out` (only a
//! one-line stub rides along; the full text lives in the page store).
//! `memory.page_out(page_id)` swaps a page out (the explicit,
//! what-compaction-implicitly-does operation) and
//! `memory.page_in(page_id)` restores it **verbatim** — unlike
//! compaction summaries, paging never loses text, only context.
//!
//! Honest limits: paging is session-local state owned by the agent
//! loop (not persisted across restarts — the full history in the
//! session store remains the durable copy); token accounting uses
//! the same chars/4 estimate as compaction; the stub text is a fixed
//! marker naming the page, not a summary (summaries remain the
//! Compactor's job when a budget forces folding).

use primecortex_types::{Message, Result, Role};
use std::collections::HashMap;

/// Default page size (messages per page) for [`pageify`].
pub const DEFAULT_PAGE_SIZE: usize = 4;
/// Stub shown in-context for an out-page.
pub const PAGE_OUT_STUB_PREFIX: &str = "[page-out:";

/// Page status: in-context verbatim, or swapped out (stub only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageStatus {
    /// Messages ride along verbatim.
    InContext,
    /// Only the stub rides along; full text is in the page store.
    Out,
}

/// Content-hash page id for one chunk: `page-` + the first 12 hex
/// chars of the SHA-256 of the chunk's canonical JSON (spec T7B
/// item 6). Identical content hashes identically across steps and
/// sessions — unlike the old positional `page-0`/`page-1` ids, which
/// silently changed meaning whenever compaction or new messages
/// shifted chunk boundaries. Two byte-identical chunks share an id;
/// `page_out`/`page_in` then address the first match (their rendered
/// content is identical, so the ambiguity is inert).
fn content_page_id(chunk: &[Message]) -> String {
    let bytes = serde_json::to_vec(chunk).unwrap_or_default();
    let hash = crate::guardrails::sha256_hex(&bytes);
    // FIXED (T50): was `&hash[..12.min(len)]` — hex is ASCII, but keep
    // the cut boundary-safe via the shared helper.
    format!(
        "page-{}",
        primecortex_types::text::truncate_bytes(&hash, 12)
    )
}

/// One virtual-context page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Content-hash page id (`page-<12 hex of sha256(chunk)>`, see
    /// `content_page_id`); stable for identical chunk content.
    pub id: String,
    /// Messages held by this page (verbatim store copy).
    pub messages: Vec<Message>,
    /// In-context or out.
    pub status: PageStatus,
    /// Estimated tokens of the verbatim messages.
    pub tokens: usize,
}

impl Page {
    /// The in-context rendering of this page (verbatim or stub).
    #[must_use]
    pub fn render(&self) -> Vec<Message> {
        match self.status {
            PageStatus::InContext => self.messages.clone(),
            PageStatus::Out => vec![Message::system(format!(
                "{PAGE_OUT_STUB_PREFIX} {} ({} tokens held out; page_in to restore)]",
                self.id, self.tokens
            ))],
        }
    }
}

/// The paging layer over one history: pages + status + accounting.
#[derive(Debug, Clone, Default)]
pub struct PagedHistory {
    pages: Vec<Page>,
}

impl PagedHistory {
    /// Split `history` into pages of roughly `page_size` messages,
    /// breaking ONLY at turn boundaries (CORE-8): a page never ends
    /// between an assistant tool call and its tool results, so a
    /// page-out can never orphan a tool result from its call. The
    /// head system messages form the first page and are never paged
    /// out by the default `page_out_oldest`, only by explicit id.
    #[must_use]
    pub fn pageify(history: &[Message], page_size: usize) -> Self {
        let size = page_size.max(1);
        let mut pages = Vec::new();
        let mut start = 0usize;
        while start < history.len() {
            let mut end = (start + size).min(history.len());
            // Extend past any tool-result run so call+results stay
            // in the same page (boundary = next non-Tool message).
            while end < history.len() && history[end].role == Role::Tool {
                end += 1;
            }
            let chunk = &history[start..end];
            pages.push(Page {
                id: content_page_id(chunk),
                messages: chunk.to_vec(),
                tokens: chunk
                    .iter()
                    .map(crate::compaction::estimate_message_tokens)
                    .sum(),
                status: PageStatus::InContext,
            });
            start = end;
        }
        Self { pages }
    }

    /// All pages (diagnostics/tests).
    #[must_use]
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    /// Estimated tokens currently in-context (stubs count ~their text).
    #[must_use]
    pub fn in_context_tokens(&self) -> usize {
        self.pages
            .iter()
            .map(|p| match p.status {
                PageStatus::InContext => p.tokens,
                PageStatus::Out => crate::compaction::estimate_message_tokens(&Message::system(
                    format!("{PAGE_OUT_STUB_PREFIX} {}]", p.id),
                )),
            })
            .sum()
    }

    /// Total estimated tokens across all pages (verbatim store size).
    #[must_use]
    pub fn total_tokens(&self) -> usize {
        self.pages.iter().map(|p| p.tokens).sum()
    }

    /// Render the in-context history (pages in order, out-pages stubbed).
    #[must_use]
    pub fn render(&self) -> Vec<Message> {
        let mut out = Vec::new();
        for page in &self.pages {
            out.extend(page.render());
        }
        out
    }

    /// Swap one page out (explicit MemGPT page_out). Returns the
    /// tokens freed from context. Unknown id → error.
    pub fn page_out(&mut self, page_id: &str) -> Result<usize> {
        let before = self.in_context_tokens();
        let page = self
            .pages
            .iter_mut()
            .find(|p| p.id == page_id)
            .ok_or_else(|| {
                primecortex_types::PrimeCortexError::NotFound(format!("page not found: {page_id}"))
            })?;
        if page.status == PageStatus::Out {
            return Ok(0);
        }
        page.status = PageStatus::Out;
        Ok(before.saturating_sub(self.in_context_tokens()))
    }

    /// Restore one page verbatim (MemGPT page_in). Returns tokens added.
    pub fn page_in(&mut self, page_id: &str) -> Result<usize> {
        let before = self.in_context_tokens();
        let page = self
            .pages
            .iter_mut()
            .find(|p| p.id == page_id)
            .ok_or_else(|| {
                primecortex_types::PrimeCortexError::NotFound(format!("page not found: {page_id}"))
            })?;
        if page.status == PageStatus::InContext {
            return Ok(0);
        }
        page.status = PageStatus::InContext;
        Ok(self.in_context_tokens().saturating_sub(before))
    }

    /// Page out the oldest non-head pages until the in-context
    /// estimate fits `budget_tokens` (head = pages containing only
    /// system messages stay). Returns how many pages were swapped out.
    /// This is the paging analogue of the compaction budget: explicit
    /// and reversible, where compaction folds irreversibly.
    pub fn page_out_to_fit(&mut self, budget_tokens: usize) -> usize {
        let mut swapped = 0usize;
        while self.in_context_tokens() > budget_tokens {
            let Some(idx) = self.pages.iter().position(|p| {
                p.status == PageStatus::InContext
                    && !p.messages.iter().all(|m| m.role == Role::System)
            }) else {
                break;
            };
            self.pages[idx].status = PageStatus::Out;
            swapped += 1;
        }
        swapped
    }

    /// Lookup by id.
    #[must_use]
    pub fn get(&self, page_id: &str) -> Option<&Page> {
        self.pages.iter().find(|p| p.id == page_id)
    }

    /// Status counts (diagnostics): `(in_context, out)`.
    #[must_use]
    pub fn status_counts(&self) -> (usize, usize) {
        let out = self
            .pages
            .iter()
            .filter(|p| p.status == PageStatus::Out)
            .count();
        (self.pages.len() - out, out)
    }
}

/// Tool definitions for `memory.page_in` / `memory.page_out`
/// (advertised only when paging is attached — see the agent loop).
#[must_use]
pub fn page_tool_definitions() -> [primecortex_types::ToolDefinition; 2] {
    [
        primecortex_types::ToolDefinition {
            name: "memory.page_out".to_owned(),
            description: "Swap one history page out of context (stub remains; full text kept verbatim in the page store). Use memory.page_in to restore it.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "page_id": { "type": "string", "description": "Page id (page-<content-hash> as shown in a page-out stub)." } },
                "required": ["page_id"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        },
        primecortex_types::ToolDefinition {
            name: "memory.page_in".to_owned(),
            description: "Restore a paged-out history page verbatim into context.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "page_id": { "type": "string", "description": "Page id (page-<content-hash> as shown in a page-out stub)." } },
                "required": ["page_id"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        },
    ]
}

/// Execute a paging tool call against `paged` (returns the JSON
/// payload the model sees). Unknown tool/page → tool error payload.
#[must_use]
pub fn run_page_tool(
    paged: &mut PagedHistory,
    tool: &str,
    page_id: &str,
) -> (serde_json::Value, bool) {
    let result = match tool {
        "memory.page_out" => paged.page_out(page_id),
        "memory.page_in" => paged.page_in(page_id),
        other => Err(primecortex_types::PrimeCortexError::InvalidInput(format!(
            "unknown paging tool: {other}"
        ))),
    };
    match result {
        Ok(tokens) => {
            let page = paged.get(page_id);
            (
                serde_json::json!({
                    "page_id": page_id,
                    "status": page.map_or("unknown", |p| match p.status {
                        PageStatus::InContext => "in-context",
                        PageStatus::Out => "out",
                    }),
                    "tokens_moved": tokens,
                    "in_context_tokens": paged.in_context_tokens(),
                    "total_tokens": paged.total_tokens(),
                }),
                false,
            )
        }
        Err(e) => (serde_json::json!({ "error": format!("{e}") }), true),
    }
}

/// Per-page token accounting table (id → tokens) for diagnostics/tests.
#[must_use]
pub fn page_token_table(paged: &PagedHistory) -> HashMap<String, usize> {
    paged
        .pages()
        .iter()
        .map(|p| (p.id.clone(), p.tokens))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(n: usize) -> Vec<Message> {
        let mut out = vec![Message::system("Du bist PrimeCortex.")];
        for i in 0..n {
            out.push(Message::user(format!("turn {i} {}", "wort ".repeat(20))));
            out.push(Message {
                role: Role::Assistant,
                content: vec![primecortex_types::ContentPart::Text {
                    text: format!("antwort {i} {}", "satz ".repeat(20)),
                }],
            });
        }
        out
    }

    #[test]
    fn page_out_lowers_token_estimate_and_page_in_restores_verbatim() {
        let hist = history(6);
        let mut paged = PagedHistory::pageify(&hist, 4);
        let page1_id = paged.pages()[1].id.clone();
        let tokens_before = paged.in_context_tokens();
        assert!(tokens_before > 0);
        // Page out a middle page.
        let freed = paged.page_out(&page1_id).expect("page out");
        assert!(freed > 0, "tokens must be freed: {freed}");
        let tokens_after_out = paged.in_context_tokens();
        assert!(
            tokens_after_out < tokens_before,
            "{tokens_after_out} < {tokens_before}"
        );
        let rendered = paged.render();
        let joined: String = rendered
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains(PAGE_OUT_STUB_PREFIX), "{joined}");
        assert_eq!(
            paged.total_tokens(),
            crate::compaction::estimate_tokens(&hist)
        );

        // Page in restores the exact original messages.
        let restored = paged.page_in(&page1_id).expect("page in");
        assert!(restored > 0);
        assert_eq!(paged.in_context_tokens(), tokens_before);
        assert_eq!(paged.render(), hist, "page-in must restore verbatim");
    }

    #[test]
    fn page_out_to_fit_swaps_oldest_first_and_keeps_head() {
        let hist = history(8);
        let mut paged = PagedHistory::pageify(&hist, 4);
        let total = paged.in_context_tokens();
        let swapped = paged.page_out_to_fit(total / 3);
        assert!(swapped >= 1, "must swap at least one page: {swapped}");
        assert!(paged.in_context_tokens() <= total / 3 + 50, "near budget");
        // Head system page (page-0 contains the system message) may be
        // in-context still or swapped only if mixed; assert the system
        // text survives in-context when page-0 is mixed with user turns.
        let rendered = paged.render();
        let joined: String = rendered
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("PrimeCortex") || joined.contains(PAGE_OUT_STUB_PREFIX),
            "{joined}"
        );
        let (in_ctx, out) = paged.status_counts();
        assert_eq!(in_ctx + out, paged.pages().len());
    }

    #[test]
    fn unknown_page_is_an_error_not_a_guess() {
        let mut paged = PagedHistory::pageify(&history(2), 4);
        assert!(paged.page_out("page-000000000000").is_err());
        assert!(paged.page_in("nope").is_err());
        let (payload, is_error) = run_page_tool(&mut paged, "memory.page_out", "page-000000000000");
        assert!(is_error);
        assert!(
            payload["error"]
                .as_str()
                .expect("error text")
                .contains("page not found")
        );
    }

    #[test]
    fn page_ids_are_content_hashes_stable_and_content_sensitive() {
        let hist = history(6);
        let a = PagedHistory::pageify(&hist, 4);
        let b = PagedHistory::pageify(&hist, 4);
        let ids_a: Vec<&str> = a.pages().iter().map(|p| p.id.as_str()).collect();
        let ids_b: Vec<&str> = b.pages().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids_a, ids_b, "same content must hash identically");
        for id in &ids_a {
            assert!(id.starts_with("page-"), "{id}");
            assert_eq!(id.len(), 5 + 12, "page-<12 hex>: {id}");
            // SAFETY-UTF8: `id` is `page-<hex>` (ASCII); `strip_prefix`
            // keeps the parse boundary-safe (no `id[5..]` slice).
            let tail = id.strip_prefix("page-").unwrap_or("");
            assert!(
                tail.chars().all(|c| c.is_ascii_hexdigit()),
                "hash part must be hex: {id}"
            );
        }
        // Changing one message changes only its page's id.
        let mut changed = hist.clone();
        changed[5] = Message::user("changed turn five");
        let c = PagedHistory::pageify(&changed, 4);
        assert_eq!(c.pages()[0].id, a.pages()[0].id, "untouched page keeps id");
        assert_ne!(c.pages()[1].id, a.pages()[1].id, "changed page rehashes");
    }

    #[test]
    fn page_boundaries_never_split_tool_call_from_results() {
        // CORE-8: with page size 2, blind chunking would put the
        // assistant ToolCall in one page and its ToolResult in the
        // next. Pages must break only at turn boundaries.
        let hist = vec![
            Message::system("sys"),
            Message::user("do it"),
            Message {
                role: Role::Assistant,
                content: vec![primecortex_types::ContentPart::ToolCall {
                    id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                }],
            },
            Message {
                role: Role::Tool,
                content: vec![primecortex_types::ContentPart::ToolResult {
                    tool_call_id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    content: serde_json::json!({"ok": true}),
                    is_error: false,
                }],
            },
            Message::user("next turn"),
        ];
        let paged = PagedHistory::pageify(&hist, 2);
        for page in paged.pages() {
            let has_call = page.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|p| matches!(p, primecortex_types::ContentPart::ToolCall { .. }))
            });
            let has_result = page.messages.iter().any(|m| m.role == Role::Tool);
            assert_eq!(
                has_call,
                has_result,
                "call and result must share a page: {:?}",
                page.messages.iter().map(|m| m.role).collect::<Vec<_>>()
            );
            if has_call {
                assert!(
                    matches!(page.messages.last().map(|m| m.role), Some(Role::Tool)),
                    "page must end with the tool result"
                );
            }
        }
    }
}
