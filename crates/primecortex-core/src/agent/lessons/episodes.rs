//! T57 episode capture + retrieval (core): store one compact
//! episode per verdict-with-feedback (idempotent, no model
//! call), retrieve top-k by BM25-over-request+feedback with a
//! recency term, corrected episodes winning ties.

use primecortex_memory::{Episode, EpisodeOutcome, MemoryStore};
use primecortex_types::{ContentPart, Message, Result};

use super::episodes_render::{render_episode, render_episodes};
use super::feedback_prefix::parse_feedback_prefix;
use super::verdict::SessionVerdict;

/// Cap helper (char-safe via `chars().take`).
fn cap_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Strip a leading feedback prefix from a request text.
#[must_use]
pub fn strip_feedback_prefix(text: &str) -> String {
    match parse_feedback_prefix(text) {
        Some((_passed, _steps, feedback)) => feedback,
        None => text.to_owned(),
    }
}

/// First user message of a transcript (prefix-stripped, capped).
#[must_use]
pub fn episode_request(messages: &[Message]) -> String {
    let Some(first) = messages
        .iter()
        .find(|m| m.role == primecortex_types::Role::User)
    else {
        return String::new();
    };
    cap_chars(&strip_feedback_prefix(&first.plain_text()), 600)
}

/// Final attempt text: last assistant text/tool summary.
#[must_use]
pub fn episode_attempt(messages: &[Message]) -> String {
    for message in messages.iter().rev() {
        let mut parts: Vec<String> = Vec::new();
        for part in &message.content {
            match part {
                ContentPart::Text { text } => {
                    let t = text.trim();
                    if !t.is_empty() {
                        parts.push(t.to_owned());
                    }
                }
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    parts.push(format!("{name} {arguments}"));
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            return cap_chars(&parts.join("\n"), 600);
        }
    }
    String::new()
}

/// Build + store the episode for one verdict-with-feedback.
/// Idempotent per (session, scope) via the store key.
pub fn store_episode(memory: &MemoryStore, cwd: &str, episode: &Episode) -> Result<String> {
    let scope = primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
    let mut stored = episode.clone();
    stored.workspace_scope = scope;
    stored.request = cap_chars(&stored.request, 600);
    stored.attempt = cap_chars(&stored.attempt, 600);
    stored.feedback = cap_chars(&stored.feedback, 1200);
    memory.put_episode(&stored)
}

/// Capture the episode for a just-recorded verdict (called from
/// the verdict path; no-op without feedback text).
pub fn capture_episode(
    memory: &MemoryStore,
    cwd: &str,
    session_id: &str,
    verdict: &SessionVerdict,
    messages: &[Message],
) -> Result<Option<String>> {
    let Some(feedback) = verdict.feedback.as_deref().filter(|f| !f.trim().is_empty()) else {
        return Ok(None);
    };
    let outcome = match verdict.outcome {
        Some(true) => EpisodeOutcome::Passed,
        Some(false) => EpisodeOutcome::Failed,
        None => EpisodeOutcome::Unknown,
    };
    let episode = Episode {
        session_id: session_id.to_owned(),
        workspace_scope: String::new(),
        request: episode_request(messages),
        attempt: episode_attempt(messages),
        outcome,
        judged: None,
        feedback: cap_chars(feedback, 1200),
        recorded_at: chrono::Utc::now().timestamp(),
        seq: None,
    };
    Ok(Some(store_episode(memory, cwd, &episode)?))
}

/// BM25-lite episode score (+ recency, corrected tiebreak).
#[must_use]
pub fn episode_score(
    prompt: &str,
    ep: &Episode,
    all: &[Episode],
    now: i64,
    current_seq: i64,
) -> f64 {
    fn tokens(text: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
            let t = raw.to_ascii_lowercase();
            if t.len() >= 3 && !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }
    let q = tokens(prompt);
    if q.is_empty() {
        return 0.0;
    }
    let doc = tokens(&format!("{} {}", ep.request, ep.feedback));
    let n_docs = all.len().max(1) as f64;
    let mut score = 0.0;
    for term in &q {
        let tf = doc.iter().filter(|t| *t == term).count() as f64;
        if tf == 0.0 {
            continue;
        }
        let df = all
            .iter()
            .filter(|e| {
                tokens(&format!("{} {}", e.request, e.feedback))
                    .iter()
                    .any(|t| t == term)
            })
            .count() as f64;
        let idf = ((n_docs - df + 0.5) / (df + 0.5)).ln().max(0.1);
        score += idf * tf / (tf + 1.5);
    }
    // T58 recency term: BM25 + w*exp(-age/h) with age in
    // SEQUENCE steps (h=20, w=0.5: a 2x BM25 gap still wins).
    let _ = now;
    let age = ep
        .seq
        .map(|s| (current_seq.saturating_sub(s)).max(0) as f64)
        .unwrap_or(50.0);
    score += super::episodes_config::RECENCY_WEIGHT
        * (-age / super::episodes_config::RECENCY_HALF_LIFE).exp();
    // Corrected episodes win ties (carry the fix).
    if ep.outcome == EpisodeOutcome::Failed {
        score += 0.01;
    }
    score
}

/// Top-k episodes for `prompt`, token-capped.
pub fn retrieve_episodes(
    memory: &MemoryStore,
    cwd: &str,
    prompt: &str,
    current_session: &str,
    k: usize,
    tokens_cap: usize,
    now: i64,
) -> Result<Vec<Episode>> {
    let _ = memory.backfill_episode_seqs(
        &primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default(),
    );
    let cur_seq = memory.scope_sequence(cwd)?;
    let all = memory.all_episodes(cwd)?;
    let mut scored: Vec<(f64, Episode)> = all
        .into_iter()
        .filter(|e| e.session_id != current_session)
        .map(|e| {
            let s = episode_score(prompt, &e, &[], now, cur_seq);
            (s, e)
        })
        .collect();
    // Recompute with corpus for idf (second pass, cheap at 500).
    let corpus: Vec<Episode> = scored.iter().map(|(_, e)| e.clone()).collect();
    for (s, e) in &mut scored {
        *s = episode_score(prompt, e, &corpus, now, cur_seq);
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.recorded_at.cmp(&a.1.recorded_at))
    });
    let budget_chars = tokens_cap.saturating_mul(4);
    let mut used = 0usize;
    let mut out: Vec<Episode> = Vec::new();
    for (_, e) in scored {
        if out.len() >= k {
            break;
        }
        let c = render_episode(&e).chars().count();
        if used + c > budget_chars && !out.is_empty() {
            break;
        }
        used += c;
        out.push(e);
    }
    Ok(out)
}

/// Candidate rows `(item_id, chars)` for turn-setup injection.
#[must_use]
pub fn episode_candidates(episodes: &[Episode]) -> Vec<(String, usize)> {
    episodes
        .iter()
        .map(|e| {
            (
                format!("episode:{}", e.session_id),
                render_episode(e).chars().count(),
            )
        })
        .collect()
}

/// Budget-chosen subset for rendering (turn-setup flags).
#[must_use]
pub fn chosen_episodes(entries: &[Episode], flags: &[bool], start: usize) -> Vec<Episode> {
    entries
        .iter()
        .enumerate()
        .filter(|(i, _)| flags[start + *i])
        .map(|(_, e)| e.clone())
        .collect()
}

/// Render the chosen episode block (turn-setup one-liner).
#[must_use]
pub fn render_chosen_episodes(entries: &[Episode], flags: &[bool], start: usize) -> String {
    render_episodes(&chosen_episodes(entries, flags, start))
}

/// Collect + push episode candidates (turn-setup one-liner).
#[allow(clippy::too_many_arguments)]
pub fn collect_and_push_episodes(
    candidates: &mut Vec<crate::agent::dynamic_context::InjectionCandidate>,
    memory: &MemoryStore,
    cwd: &str,
    prompt: &str,
    current_session: &str,
    mode: super::episodes_config::EpisodesMode,
    k: usize,
    recent_r: usize,
    tokens: usize,
) -> Vec<Episode> {
    let entries = super::episodes_window::retrieve_episodes_window(
        memory,
        cwd,
        prompt,
        current_session,
        mode,
        k,
        recent_r,
        tokens,
        chrono::Utc::now().timestamp(),
    )
    .unwrap_or_default();
    candidates.extend(
        episode_candidates(&entries)
            .into_iter()
            .map(|(item_id, chars)| {
                crate::agent::dynamic_context::InjectionCandidate::store_row(
                    "episode", item_id, chars,
                )
            }),
    );
    entries
}
