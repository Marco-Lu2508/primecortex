//! T53 environment-fact retrieval: workspace-scoped `fact`
//! entries written by feedback reflection, ranked by the
//! existing recall (BM25/importance/recency) and filtered to
//! currently-valid rows (superseded facts excluded).

use super::feedback_reflect::{FeedbackItem, FeedbackItemKind};
use primecortex_memory::{MemoryStore, RecallQuery, RelationKind};
use primecortex_types::{MemoryEntry, MemoryKind, Result};

/// Tag prefix marking a feedback environment fact and its scope:
/// `envfact:<fpws-hash>` (the workspace fingerprint scope).
pub const ENVFACT_TAG_PREFIX: &str = "envfact:";

/// The scope tag for one workspace fingerprint scope string.
#[must_use]
pub fn envfact_tag(workspace_scope: &str) -> String {
    format!("{ENVFACT_TAG_PREFIX}{workspace_scope}")
}

/// Currently-valid workspace facts relevant to `prompt`, newest corrections winning.
pub fn facts_for_workspace_at(
    store: &MemoryStore,
    cwd: &str,
    prompt: &str,
    limit: usize,
    now: i64,
) -> Result<Vec<MemoryEntry>> {
    let Some(scope) = primecortex_memory::workspace_scope(std::path::Path::new(cwd)) else {
        return Ok(Vec::new());
    };
    let tag = envfact_tag(&scope);
    let mut query = RecallQuery::at(prompt, now);
    query.tags = vec![tag];
    // T56 ranking: relevance x confidence x recency (recall
    // supplies the relevance/importance score; confidence and
    // a 30-day recency decay reweight it, durable merged facts
    // with reinforced confidence win the slots).
    let hits = store.recall_scored(&query, limit.saturating_mul(4).max(limit))?;
    let mut scored: Vec<(f64, MemoryEntry)> = Vec::new();
    for hit in hits {
        let e = hit.entry;
        if e.kind != MemoryKind::Fact || !e.is_valid_at(now) {
            continue;
        }
        let age_days = ((now - e.last_used_at).max(0) as f64) / 86_400.0;
        let recency = (-age_days / 30.0).exp();
        let relevance = hit.score.total.max(0.01) as f64;
        scored.push((relevance * f64::from(e.confidence) * recency, e));
    }
    // T58: contradiction-demoted facts stop injecting until
    // a later passed session re-confirms them.
    let cur_seq = store
        .scope_sequence_for_scope(
            &primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default(),
        )
        .unwrap_or(1);
    scored.retain(|(_, e)| {
        !store
            .item_contradiction_demoted(&e.id.to_string(), cur_seq)
            .unwrap_or(false)
    });
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<MemoryEntry> = scored.into_iter().map(|(_, e)| e).collect();
    // Corrections carry high importance; keep recall order but
    // drop any fact a same-scope correction superseded whose
    // validity window still overlaps `now` (defensive: validity
    // already excludes them, this covers tag-only readers).
    out.retain(|e| e.valid_until.is_none_or(|u| now < u));
    out.truncate(limit);
    Ok(out)
}

/// Render the labelled injection block (empty when no facts).
/// T58: age labels when sequence numbers are known; the drift
/// rule tells the model recent evidence wins over older facts.
#[must_use]
pub fn render_env_facts(facts: &[MemoryEntry]) -> String {
    render_env_facts_at(facts, None)
}

/// [`render_env_facts`] with the scope's current sequence.
#[must_use]
pub fn render_env_facts_at(facts: &[MemoryEntry], current_seq: Option<i64>) -> String {
    if facts.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\nKnown facts about this environment (from earlier sessions):\n         When recent episodes contradict an older fact, the recent evidence wins; older facts are hints, not rules.\n",
    );
    for fact in facts {
        match (fact.verdict_seq, current_seq) {
            (Some(seq), Some(cur)) => {
                out.push_str(&format!(
                    "- {} (learned {} requests ago)\n",
                    fact.text,
                    cur.saturating_sub(seq)
                ));
            }
            _ => out.push_str(&format!("- {}\n", fact.text)),
        }
    }
    out
}

/// Turn-setup collector (T53): workspace facts for `cwd` +
/// `prompt`, mapped to injection candidates by the caller.
/// Returns entries in recall order (≤ `limit`), currently valid.
pub fn collect_env_facts(
    store: &MemoryStore,
    cwd: &str,
    prompt: &str,
    limit: usize,
) -> Vec<MemoryEntry> {
    let facts = facts_for_workspace_at(store, cwd, prompt, limit, chrono::Utc::now().timestamp())
        .unwrap_or_default();
    // T56 token cap (~1 token ~= 4 chars heuristic): keep the
    // ranked prefix fitting env_facts_tokens.
    let budget_chars = super::fact_merge::env_facts_tokens() * 4;
    let mut used = 0usize;
    let mut out: Vec<MemoryEntry> = Vec::new();
    for f in facts {
        let c = format!("- {}\n", f.text).chars().count();
        if used + c > budget_chars && !out.is_empty() {
            break;
        }
        used += c;
        out.push(f);
    }
    out
}

/// Candidate rows `(item_id, chars)` for turn-setup injection.
#[must_use]
pub fn env_fact_candidates(facts: &[MemoryEntry]) -> Vec<(String, usize)> {
    facts
        .iter()
        .map(|f| (f.id.to_string(), format!("- {}\n", f.text).chars().count()))
        .collect()
}

/// Budget-chosen subset for rendering (turn-setup flags).
#[must_use]
pub fn chosen_env_facts(entries: &[MemoryEntry], flags: &[bool], start: usize) -> Vec<MemoryEntry> {
    entries
        .iter()
        .enumerate()
        .filter(|(i, _)| flags[start + *i])
        .map(|(_, e)| e.clone())
        .collect()
}

/// Store one fact/correction item as a workspace-scoped `fact`
/// entry (evidence = session id tag), superseding contradicted
/// same-scope facts when the item is a correction.
pub(crate) fn store_feedback_fact(
    memory: &MemoryStore,
    item: &FeedbackItem,
    session_id: &str,
    cwd: &str,
) -> Result<Option<String>> {
    if super::discovered_guard::contains_secret_like(&item.text) {
        return Ok(None);
    }
    // T56 durability gate: refuse one-off results (ledgered),
    // keep only the rule clause of mixed texts.
    let text = match super::fact_durability::gate_fact_durability(&item.text) {
        super::fact_durability::DurabilityVerdict::Keep => item.text.clone(),
        super::fact_durability::DurabilityVerdict::KeepPart(part) => part,
        super::fact_durability::DurabilityVerdict::Refuse => {
            let scope_s =
                primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
            let _ = memory.ledger_reject(
                &item.text,
                &scope_s,
                super::fact_durability::REJECT_ONE_OFF,
                "fact is a one-off result tied to one request",
            );
            return Ok(None);
        }
    };
    let scope = primecortex_memory::workspace_scope(std::path::Path::new(cwd));
    // T56 merge: same normalised key + polarity in scope ->
    // reinforce existing row instead of duplicating.
    if let Some(existing) = super::fact_merge::find_mergeable_fact(memory, &text, &scope) {
        return super::fact_merge::reinforce_fact(memory, &existing, session_id);
    }
    let mut entry = MemoryEntry::new(MemoryKind::Fact, text);
    // T58: stamp with the scope sequence at write time.
    if let Some(scope) = &scope
        && let Ok(seq) = memory.alloc_scope_seq(scope)
    {
        entry.verdict_seq = Some(seq);
    }
    entry.importance = Some(if item.kind == FeedbackItemKind::Correction {
        9
    } else {
        7
    });
    entry.source_text = Some(format!("feedback session {session_id}"));
    if let Some(scope) = &scope {
        entry.tags = vec![envfact_tag(scope)];
    }
    entry.tags.push(format!("src:{session_id}"));
    let id = memory.upsert(&entry)?;
    if item.kind == FeedbackItemKind::Correction
        && let Some(scope) = &scope
    {
        supersede_contradicted_facts(memory, &id, &entry.tags, scope)?;
    }
    Ok(Some(id))
}

/// Supersede same-scope facts whose text shares the correction's
/// subject tokens but states a different value (schema drift):
/// the correction wins, older rows close their validity window.
fn supersede_contradicted_facts(
    memory: &MemoryStore,
    new_id: &str,
    new_tags: &[String],
    scope: &str,
) -> Result<()> {
    let _ = scope;
    let Some(new_entry) = memory.get(new_id)? else {
        return Ok(());
    };
    let new_tokens = subject_tokens(&new_entry.text);
    if new_tokens.is_empty() {
        return Ok(());
    }
    let tag = new_tags
        .iter()
        .find(|t| t.starts_with("envfact:"))
        .cloned()
        .unwrap_or_default();
    let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![tag];
    let hits = memory.recall_scored(&query, 50)?;
    for hit in hits {
        let old = hit.entry;
        if old.id.to_string() == new_id || old.kind != MemoryKind::Fact {
            continue;
        }
        if old.text == new_entry.text {
            continue;
        }
        let old_tokens = subject_tokens(&old.text);
        let shared = new_tokens.iter().filter(|t| old_tokens.contains(t)).count();
        // Same subject (≥2 shared content tokens incl. a
        // backticked name) but different statement → supersede.
        let same_subject = shared >= 2;
        if same_subject {
            let _ = memory.add_relation(new_id, RelationKind::Supersedes, &old.id.to_string(), 1.0);
        }
    }
    Ok(())
}

/// Content tokens of a fact statement (backticked names weigh
/// double): stopword-filtered length ≥ 4 words.
pub(crate) fn subject_tokens_pub(text: &str) -> Vec<String> {
    subject_tokens(text)
}

fn subject_tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.') {
        let tok = raw.to_ascii_lowercase();
        if tok.len() >= 4
            && !matches!(
                tok.as_str(),
                "this" | "that" | "with" | "from" | "have" | "were" | "when" | "then" | "than"
            )
            && !out.contains(&tok)
        {
            out.push(tok);
        }
    }
    out
}

/// Render the budget-chosen env-fact block (turn-setup one-liner).
#[must_use]
pub fn render_chosen_env_facts(entries: &[MemoryEntry], flags: &[bool], start: usize) -> String {
    render_env_facts(&chosen_env_facts(entries, flags, start))
}

/// Drop validity-closed (superseded) hits from a recall pick.
pub fn retain_valid_hits(hits: &mut Vec<primecortex_memory::ScoredEntry<MemoryEntry>>) {
    let now = chrono::Utc::now().timestamp();
    hits.retain(|h| h.entry.is_valid_at(now));
}
