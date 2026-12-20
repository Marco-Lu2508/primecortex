//! Message search: CortexDB FTS candidates, then the exact legacy
//! term-frequency ranking, snippets and role filter in memory.

use primecortex_db::{FtsMode, KeyReader, MAX_TERM_PREFIX_EXPANSIONS};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};

use super::api::{SessionStore, T_MESSAGES, db_err, read_meta};
use super::state::SessionHit;
use std::collections::HashMap;

pub(crate) fn message_search_text(message: &Message) -> String {
    let mut out = String::new();
    for part in &message.content {
        match part {
            ContentPart::Text { text } | ContentPart::Thinking { text } => {
                out.push_str(text);
                out.push('\n');
            }
            ContentPart::ToolCall {
                name, arguments, ..
            } => {
                out.push_str(name);
                out.push(' ');
                out.push_str(&arguments.to_string());
                out.push('\n');
            }
            ContentPart::ToolResult { name, content, .. } => {
                out.push_str(name);
                out.push(' ');
                out.push_str(&content.to_string());
                out.push('\n');
            }
            ContentPart::Media {
                mime_type,
                filename,
                ..
            } => {
                if let Some(name) = filename {
                    out.push_str(name);
                    out.push(' ');
                }
                out.push_str(mime_type);
                out.push('\n');
            }
            ContentPart::ThoughtSignature { .. } => {}
        }
    }
    out
}

/// Best-effort snippet with `[term]` highlights: the window around
/// the first matched term (expanded to whole lines), falling back to
/// the head of the text. The old FTS snippet capped at 16 tokens —
/// this window is comparable in spirit (a few lines around the hit).
/// Lowercasing and boundary rounding now live in
/// `primecortex_types::text` (`offset_preserving_lowercase`,
/// `floor_char_boundary`); indices found in the copy are therefore
/// always char boundaries of the original as well.
use primecortex_types::text::{floor_char_boundary, offset_preserving_lowercase};

pub(crate) fn highlight_snippet(text: &str, terms: &[String]) -> String {
    let lower = offset_preserving_lowercase(text);
    let mut best: Option<(usize, usize)> = None; // (byte idx, term len)
    for term in terms {
        if let Some(idx) = lower.find(term.as_str())
            && best.is_none_or(|(b, _)| idx < b)
        {
            best = Some((idx, term.len()));
        }
    }
    let Some((idx, _len)) = best else {
        return text.trim_end_matches('\n').chars().take(1_000).collect();
    };
    // Expand to whole lines around the hit.
    // SAFETY-UTF8: `idx` is a boundary of `text` (found in the
    // offset-preserving copy); `floor_char_boundary` keeps it so.
    #[allow(clippy::string_slice)]
    let start = text[..floor_char_boundary(text, idx)]
        .rfind('\n')
        .map_or(0, |p| p + 1);
    // `idx + 2000` can land inside a multi-byte char (e.g. `♣`, 3 bytes).
    let window_end = floor_char_boundary(text, idx + 2_000);
    // SAFETY-UTF8: `window_end` is a boundary by construction.
    #[allow(clippy::string_slice)]
    let head = &text[..window_end];
    let mut end = if window_end >= text.len() {
        window_end
    } else {
        head.rfind('\n').unwrap_or(window_end)
    };
    if end <= start {
        end = window_end;
    }
    // SAFETY-UTF8: `start`/`end` are boundaries (line starts / window end).
    #[allow(clippy::string_slice)]
    let window = &text[start..end];
    let mut snippet = window.trim_end_matches('\n').to_owned();
    // Wrap every case-insensitive occurrence of every term in […] —
    // matches on the lowercased copy, applied to the original text so
    // casing is preserved.
    let lower_snippet = offset_preserving_lowercase(&snippet);
    let mut marked: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let mut from = 0usize;
        while from + term.len() <= lower_snippet.len() {
            // SAFETY-UTF8: `from` only ever lands just past a matched
            // term in `lower_snippet` (offset-identical to `snippet`).
            #[allow(clippy::string_slice)]
            let found = lower_snippet[from..].find(term.as_str());
            match found {
                Some(rel) => {
                    let s = from + rel;
                    marked.push((s, s + term.len()));
                    from = s + term.len();
                }
                None => break,
            }
        }
    }
    marked.sort_unstable();
    if !marked.is_empty() {
        let mut out = String::with_capacity(snippet.len() + marked.len() * 2);
        let mut cursor = 0usize;
        let mut prev_end = 0usize;
        for (s, e) in marked {
            if s < prev_end {
                continue; // overlapping term: keep the first wrap
            }
            if s > cursor {
                // SAFETY-UTF8: `cursor`/`s` are boundaries (match ends in
                // the offset-preserving copy of `snippet`).
                #[allow(clippy::string_slice)]
                out.push_str(&snippet[cursor..s]);
            }
            out.push('[');
            // SAFETY-UTF8: `s`/`e` are boundaries (see above).
            #[allow(clippy::string_slice)]
            out.push_str(&snippet[s..e]);
            out.push(']');
            cursor = e;
            prev_end = e;
        }
        // SAFETY-UTF8: `cursor` is a boundary (see above) or 0.
        #[allow(clippy::string_slice)]
        out.push_str(&snippet[cursor..]);
        snippet = out;
    }
    snippet
}

/// One action-recording row returned by [`SessionStore::query_action_audit`]
/// (Grok Bot 90-day Action Recording + Muse activity trail parity).
impl SessionStore {
    /// Tokenized search over every session's messages, ranked by
    /// term frequency (most term occurrences first) with
    /// `[…]`-highlighted snippets. Candidates come from the
    /// CortexDB full-text index over `messages` with last-term
    /// prefix expansion (type-ahead on the final query term);
    /// ranking counts the index tokenizer's folded tokens (exact
    /// per term, prefix for the last term), snippets and the role
    /// filter are the legacy logic, so ordering for exact-token
    /// queries is pinned by fixture parity tests (BM25 order alone
    /// is not the result). An effectively-empty query (or
    /// `limit == 0`, or an empty `role_filter`) yields an empty
    /// result.
    pub fn search_messages(
        &self,
        query: &str,
        limit: usize,
        role_filter: Option<&[Role]>,
    ) -> Result<Vec<SessionHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(roles) = role_filter
            && roles.is_empty()
        {
            return Ok(Vec::new());
        }
        // Derive terms with the index tokenizer (folding included) so
        // scoring sees the same tokens the FTS index stored; the last
        // term prefix-matches (type-ahead), earlier terms exact.
        let terms: Vec<String> = primecortex_db::fts::tokenize(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let total = self.db.count_prefix(T_MESSAGES, b"").map_err(db_err)?;
        let candidates = self
            .db
            .search_text_term_prefix(
                T_MESSAGES,
                query,
                FtsMode::Or,
                None,
                total.max(1),
                MAX_TERM_PREFIX_EXPANSIONS,
            )
            .map_err(db_err)?;
        let mut hits: Vec<(usize, SessionHit)> = Vec::new();
        let mut metas: HashMap<String, Option<super::state::StoredSessionMeta>> = HashMap::new();
        for (key, _bm25) in candidates {
            let mut reader = KeyReader::new(&key);
            let sid = reader
                .str()
                .map_err(|e| PrimeCortexError::Storage(format!("message key decode: {e}")))?;
            let seq = reader
                .u64()
                .map_err(|e| PrimeCortexError::Storage(format!("message key decode: {e}")))?;
            let Some(bytes) = self.db.get(T_MESSAGES, &key).map_err(db_err)? else {
                continue;
            };
            let msg: Message = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("stored message decode: {e}")))?;
            if let Some(roles) = role_filter
                && !roles.contains(&msg.role)
            {
                continue;
            }
            let text = message_search_text(&msg);
            if text.trim().is_empty() {
                continue;
            }
            // Score over the folded token stream (same tokenizer as
            // the index): exact token counts per term, except the
            // last term, which counts tokens it prefixes. Without
            // this, prefix candidates would score 0 and be dropped.
            let haystack_tokens = primecortex_db::fts::tokenize(&text);
            let last_idx = terms.len() - 1;
            let mut score = 0usize;
            let mut matched_any = false;
            for (idx, term) in terms.iter().enumerate() {
                let count = if idx == last_idx {
                    haystack_tokens
                        .iter()
                        .filter(|tok| tok.starts_with(term.as_str()))
                        .count()
                } else {
                    haystack_tokens.iter().filter(|tok| *tok == term).count()
                };
                if count > 0 {
                    matched_any = true;
                }
                score += count;
            }
            if !matched_any {
                continue;
            }
            let meta = metas
                .entry(sid.clone())
                .or_insert_with(|| read_meta(&self.db, &sid).ok().flatten());
            let Some(meta) = meta else {
                continue;
            };
            hits.push((
                score,
                SessionHit {
                    session_id: meta.session.id,
                    title: meta.session.title.clone(),
                    message_id: i64::try_from(seq).unwrap_or(i64::MAX),
                    role: msg.role,
                    snippet: highlight_snippet(&text, &terms),
                    updated_at: meta.session.updated_at,
                },
            ));
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.session_id.to_string().cmp(&b.1.session_id.to_string()))
                .then_with(|| a.1.message_id.cmp(&b.1.message_id))
        });
        hits.truncate(limit);
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }
}

#[cfg(test)]
mod highlight_tests {
    use super::highlight_snippet;

    /// Regression (CL-Bench poker prompts): the 200-byte window ended
    /// inside `♣` and `text[..window_end]` panicked ("end byte index 214
    /// is not a char boundary"), which crashed every `primecortex run`
    /// whose session history contained card suits.
    #[test]
    fn window_end_inside_multibyte_char_does_not_panic() {
        for pad in 0..6 {
            let text = format!("hand {}{}", "x".repeat(pad), "♣♦♥♠".repeat(600));
            let out = highlight_snippet(&text, &["hand".to_owned()]);
            assert!(out.starts_with("[hand]"), "{out}");
        }
    }

    /// A char whose lowercase has another byte length (`İ` → `i̇`) before
    /// the hit used to shift every index found in the lowercased copy.
    #[test]
    fn length_changing_lowercase_keeps_offsets_valid() {
        let text = format!("İİİ Wert {} ende", "ü".repeat(150));
        let out = highlight_snippet(&text, &["wert".to_owned()]);
        assert!(out.contains("[Wert]"), "{out}");
    }

    #[test]
    fn highlight_snippet_preserves_multi_line_structured_payload_beyond_200_bytes() {
        let text = format!(
            "Scan 44 peaks\n{}\ntail_marker_151_7",
            "entry alpha=1 beta=2 gamma=3\n".repeat(18)
        );
        assert!(text.len() > 500);
        let out = highlight_snippet(&text, &["scan".to_owned()]);
        assert!(
            out.contains("tail_marker_151_7"),
            "snippet must preserve multi-line records beyond 200 bytes: {out}"
        );
    }

    #[test]
    fn highlight_snippet_preserves_full_18_item_json_beyond_1200_bytes() {
        let big_json = format!(
            "\"records\": [{}]",
            (1..=22)
                .map(|i| format!("{{\"id\": \"tx_{i:02}\", \"center\": {:.1}, \"band\": 15.0, \"power\": -39.0}}", i as f64 * 10.0))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(big_json.len() > 1_400, "len={}", big_json.len());
        let snippet = highlight_snippet(&big_json, &["records".to_owned()]);
        assert!(
            snippet.contains("tx_22"),
            "22nd item must survive snippet: {snippet}"
        );
    }
}
