//! Message search: CortexDB FTS candidates, then the exact legacy
//! term-frequency ranking, snippets and role filter in memory.

use primecortex_db::{FtsMode, KeyReader};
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
pub(crate) fn highlight_snippet(text: &str, terms: &[String]) -> String {
    let lower = text.to_lowercase();
    let mut best: Option<(usize, usize)> = None; // (byte idx, term len)
    for term in terms {
        if let Some(idx) = lower.find(term.as_str())
            && best.is_none_or(|(b, _)| idx < b)
        {
            best = Some((idx, term.len()));
        }
    }
    let Some((idx, _len)) = best else {
        return text.trim_end_matches('\n').chars().take(240).collect();
    };
    // Expand to whole lines around the hit.
    let start = text[..idx.min(text.len())].rfind('\n').map_or(0, |p| p + 1);
    let window_end = (idx + 200).min(text.len());
    let mut end = text[..window_end].rfind('\n').unwrap_or(window_end);
    if end <= start {
        end = window_end;
    }
    let mut snippet = text[start..end].trim_end_matches('\n').to_owned();
    // Wrap every case-insensitive occurrence of every term in […] —
    // matches on the lowercased copy, applied to the original text so
    // casing is preserved.
    let lower_snippet = snippet.to_lowercase();
    let mut marked: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let mut from = 0usize;
        while from + term.len() <= lower_snippet.len() {
            match lower_snippet[from..].find(term.as_str()) {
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
                out.push_str(&snippet[cursor..s]);
            }
            out.push('[');
            out.push_str(&snippet[s..e]);
            out.push(']');
            cursor = e;
            prev_end = e;
        }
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
    /// CortexDB full-text index over `messages`; ranking, snippets
    /// and the role filter are the exact legacy logic, so ordering
    /// is pinned by fixture parity tests (BM25 order alone is not
    /// the result). An effectively-empty query (or `limit == 0`, or
    /// an empty `role_filter`) yields an empty result.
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
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|t| {
                t.trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase()
            })
            .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let total = self.db.count_prefix(T_MESSAGES, b"").map_err(db_err)?;
        let candidates = self
            .db
            .search_text(T_MESSAGES, query, FtsMode::Or, None, total.max(1))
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
            let lower = text.to_lowercase();
            let mut score = 0usize;
            let mut matched_any = false;
            for term in &terms {
                let count = lower.matches(term.as_str()).count();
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
