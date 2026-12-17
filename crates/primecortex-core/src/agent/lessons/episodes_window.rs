//! T58 recent-episode window retrieval (split from
//! `episodes.rs`): R most recent + top-k similar, deduped,
//! recent priority under the cap, chronological render order.

use primecortex_memory::{Episode, MemoryStore};
use primecortex_types::Result;

use super::episodes::retrieve_episodes;
use super::episodes_render::render_episode;

/// T58 window retrieval: top-k similar PLUS the R most recent
/// episodes (deduped), recent priority under the token cap,
/// rendered chronologically by sequence. Current session out.
#[allow(clippy::too_many_arguments)]
pub fn retrieve_episodes_window(
    memory: &MemoryStore,
    cwd: &str,
    prompt: &str,
    current_session: &str,
    mode: super::episodes_config::EpisodesMode,
    k: usize,
    recent_r: usize,
    tokens_cap: usize,
    now: i64,
) -> Result<Vec<Episode>> {
    if !mode.enabled() {
        return Ok(Vec::new());
    }
    let similar = retrieve_episodes(memory, cwd, prompt, current_session, k, tokens_cap, now)?;
    let scope = primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
    let _ = memory.backfill_episode_seqs(&scope);
    let mut recent: Vec<Episode> = memory
        .all_episodes(cwd)?
        .into_iter()
        .filter(|e| e.session_id != current_session)
        .collect();
    recent.sort_by_key(|e| e.seq.unwrap_or(0));
    let recent_window: Vec<Episode> = recent.iter().rev().take(recent_r).cloned().collect();
    // Merge: recent first (priority under cap), then similar
    // not already present; final order chronological by seq.
    let budget_chars = tokens_cap.saturating_mul(4);
    let mut merged: Vec<Episode> = Vec::new();
    let mut used = 0usize;
    let push_capped = |e: Episode, merged: &mut Vec<Episode>, used: &mut usize| {
        if merged.iter().any(|x| x.session_id == e.session_id) {
            return;
        }
        let c = render_episode(&e).chars().count();
        if *used + c > budget_chars && !merged.is_empty() {
            return;
        }
        *used += c;
        merged.push(e);
    };
    for e in recent_window.iter().rev() {
        push_capped(e.clone(), &mut merged, &mut used);
    }
    for e in &similar {
        push_capped(e.clone(), &mut merged, &mut used);
    }
    merged.sort_by_key(|e| e.seq.unwrap_or(0));
    Ok(merged)
}
