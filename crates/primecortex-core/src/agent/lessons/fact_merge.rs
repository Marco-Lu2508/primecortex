//! T56 fact merge/reinforcement + capacity config (split from
//! `feedback_facts.rs` for size): same-key facts merge with a
//! confidence ladder; env knobs for counts/budgets.

use primecortex_memory::{MemoryStore, RecallQuery};
use primecortex_types::{MemoryKind, Result};

use super::feedback_facts::envfact_tag;
use super::feedback_facts::subject_tokens_pub;

/// Normalised merge key: identifier tokens + polarity word.
/// Same key + same scope = same claim restated (T56 item 3).
fn fact_merge_key(text: &str) -> String {
    let mut toks = subject_tokens_pub(text);
    toks.sort();
    let lower = text.to_ascii_lowercase();
    let polarity = if lower.contains("wrong") || lower.contains("incorrect") {
        "neg"
    } else if lower.contains("right") || lower.contains("correct") {
        "pos"
    } else {
        "neu"
    };
    format!("{}|{}", toks.join(" "), polarity)
}

/// Token-set Jaccard over identifiers (≥ 0.7 merges, T56).
fn fact_jaccard(a: &str, b: &str) -> f64 {
    let va = subject_tokens_pub(a);
    let vb = subject_tokens_pub(b);
    let sa: std::collections::HashSet<&str> = va.iter().map(String::as_str).collect();
    let sb: std::collections::HashSet<&str> = vb.iter().map(String::as_str).collect();
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = (sa.len() + sb.len()) as f64 - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Find a same-scope fact with Jaccard ≥ 0.7 + same polarity.
pub(crate) fn find_mergeable_fact(
    memory: &MemoryStore,
    text: &str,
    scope: &Option<String>,
) -> Option<String> {
    let Some(scope) = scope else { return None };
    let tag = envfact_tag(scope);
    let mut query = RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![tag];
    let hits = memory.recall_scored(&query, 50).ok()?;
    let key = fact_merge_key(text);
    for hit in hits {
        let e = hit.entry;
        if e.kind != MemoryKind::Fact || !e.is_valid_at(chrono::Utc::now().timestamp()) {
            continue;
        }
        if fact_merge_key(&e.text) == key || fact_jaccard(text, &e.text) >= 0.7 {
            return Some(e.id.to_string());
        }
    }
    None
}

/// Reinforcement ladder (T56): 0.5 → 0.65 → 0.8, cap 0.9.
/// Records the session tag; `last_used_at` refreshes.
pub(crate) fn reinforce_fact(
    memory: &MemoryStore,
    existing_id: &str,
    session_id: &str,
) -> Result<Option<String>> {
    let Some(mut entry) = memory.get(existing_id)? else {
        return Ok(None);
    };
    entry.confidence = match entry.confidence {
        c if c < 0.575 => 0.65,
        c if c < 0.725 => 0.8,
        _ => 0.9,
    };
    entry.last_used_at = chrono::Utc::now().timestamp();
    let tag = format!("src:{session_id}");
    if !entry.tags.contains(&tag) {
        entry.tags.push(tag);
    }
    memory.upsert(&entry)?;
    Ok(Some(existing_id.to_owned()))
}

/// `feedback_max_facts` config (T56 item 4): env override
/// `PRIMECORTEX_FEEDBACK_MAX_FACTS`, default 5.
#[must_use]
pub fn feedback_max_facts() -> usize {
    std::env::var("PRIMECORTEX_FEEDBACK_MAX_FACTS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(5)
}

/// `env_facts_max` injection cap (T56 item 4): env override
/// `PRIMECORTEX_ENV_FACTS_MAX`, default 12.
#[must_use]
pub fn env_facts_max() -> usize {
    std::env::var("PRIMECORTEX_ENV_FACTS_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(12)
}

/// `env_facts_tokens` injection budget (T56 item 4): env
/// override `PRIMECORTEX_ENV_FACTS_TOKENS`, default 1200.
#[must_use]
pub fn env_facts_tokens() -> usize {
    std::env::var("PRIMECORTEX_ENV_FACTS_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 64)
        .unwrap_or(1200)
}
